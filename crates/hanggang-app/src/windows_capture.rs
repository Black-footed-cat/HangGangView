use std::{mem::size_of, path::Path};

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use windows::{
    core::{factory, Interface, PWSTR},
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
                CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
                GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
                DIB_RGB_COLORS,
            },
        },
        Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS},
        System::{
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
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
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub exe_name: String,
    pub is_game_priority: bool,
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

pub fn enumerate_windows(exclude_hwnd: isize) -> Vec<CaptureTarget> {
    struct Search {
        exclude: isize,
        targets: Vec<CaptureTarget>,
    }

    unsafe extern "system" fn visit(hwnd: HWND, param: LPARAM) -> BOOL {
        // EnumWindows calls back synchronously on this thread.
        let search = &mut *(param.0 as *mut Search);
        let mut rect = RECT::default();
        let mut cloaked = 0u32;
        if hwnd.0 as isize == search.exclude
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
            || GetClientRect(hwnd, &mut rect).is_err()
            || rect.right <= 0 || rect.bottom <= 0
        {
            return BOOL(1);
        }
        let _ = DwmGetWindowAttribute(
            hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), size_of::<u32>() as u32,
        );
        let mut title = [0u16; 512];
        let len = GetWindowTextW(hwnd, &mut title);
        if cloaked != 0 || len <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&title[..len as usize]).trim().to_owned();
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || title.is_empty() {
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
            hwnd: hwnd.0 as isize, pid, title, exe_name, is_game_priority,
        });
        BOOL(1)
    }

    let mut search = Search { exclude: exclude_hwnd, targets: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize));
    }
    search.targets.sort_by_cached_key(|t| (!t.is_game_priority, t.title.to_lowercase()));
    search.targets
}

pub fn valid_target(target: &CaptureTarget) -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(HWND(target.hwnd as _), Some(&mut pid)) };
    pid != 0 && pid == target.pid
}

/// Captures a compact 240x135 PNG data URL for the visual window picker.
pub fn capture_window_thumbnail(hwnd_raw: isize) -> Option<String> {
    const TW: usize = 240;
    const TH: usize = 135;
    let hwnd = HWND(hwnd_raw as _);
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect).ok()? };
    let sw = (rect.right - rect.left).max(0) as usize;
    let sh = (rect.bottom - rect.top).max(0) as usize;
    if sw < 16 || sh < 16 || sw > 8192 || sh > 8192 {
        return None;
    }
    let bgra = unsafe {
        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmp = CreateCompatibleBitmap(screen_dc, sw as i32, sh as i32);
        let old = SelectObject(mem_dc, bmp);
        // PW_RENDERFULLCONTENT (2) captures D3D/DXGI/Chromium windows cleanly.
        let ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(2)).as_bool();
        let mut pixels = vec![0u8; sw * sh * 4];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: sw as i32,
                biHeight: -(sh as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = if ok {
            GetDIBits(
                mem_dc,
                bmp,
                0,
                sh as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(HWND::default(), screen_dc);
        if rows == 0 {
            return None;
        }
        pixels
    };

    // Fast nearest/box downsample to 240x135 RGB PNG
    let mut rgb = vec![0u8; TW * TH * 3];
    for y in 0..TH {
        let sy = (y * sh / TH).min(sh - 1);
        for x in 0..TW {
            let sx = (x * sw / TW).min(sw - 1);
            let src = (sy * sw + sx) * 4;
            let dst = (y * TW + x) * 3;
            rgb[dst] = bgra[src + 2];
            rgb[dst + 1] = bgra[src + 1];
            rgb[dst + 2] = bgra[src];
        }
    }
    let mut out = Vec::with_capacity(16 * 1024);
    let mut enc = png::Encoder::new(&mut out, TW as u32, TH as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().ok()?;
    writer.write_image_data(&rgb).ok()?;
    writer.finish().ok()?;
    Some(format!("data:image/png;base64,{}", STANDARD.encode(out)))
}

pub struct CapturedFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub struct WgcCapturer {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    winrt: IDirect3DDevice,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    size: SizeInt32,
    copy: Option<ID3D11Texture2D>,
    pub error: Option<anyhow::Error>,
}

impl WgcCapturer {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, hwnd: isize) -> Result<Self> {
        let dxgi: IDXGIDevice = device.cast()?;
        let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(hwnd as _))? };
        let size = item.Size()?;
        ensure!(size.Width > 0 && size.Height > 0, "창 크기를 확인하세요");
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt, FORMAT, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(true);
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;
        Ok(Self {
            session, pool, winrt, device: device.clone(), context: context.clone(),
            size, copy: None, error: None,
        })
    }

    pub fn try_acquire_frame(&mut self) -> Option<CapturedFrame> {
        match self.acquire() {
            Ok(frame) => frame,
            Err(err) => {
                self.error = Some(err);
                None
            }
        }
    }

    fn acquire(&mut self) -> Result<Option<CapturedFrame>> {
        // A null WinRT object (empty queue) is projected as Err(S_OK).
        let mut frame = match self.pool.TryGetNextFrame() {
            Ok(frame) => frame,
            Err(err) if err.code().is_ok() => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        // The source may run at 144 Hz while we send 30 fps. Prefer the
        // newer of the two pool surfaces, without copying the stale one.
        if let Ok(latest) = self.pool.TryGetNextFrame() {
            frame.Close()?;
            frame = latest;
        }
        let size = frame.ContentSize()?;
        if size.Width <= 0 || size.Height <= 0 {
            frame.Close()?;
            return Ok(None);
        }
        if size != self.size {
            frame.Close()?;
            drop(frame);
            self.copy = None;
            self.pool.Recreate(&self.winrt, FORMAT, 2, size)?;
            self.size = size;
            return Ok(None);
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
            self.context.CopyResource(&texture, &source);
            frame.Close()?;
            Ok(Some(CapturedFrame { texture, width, height }))
        }
    }
}

impl Drop for WgcCapturer {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::is_auto_share_game_exe;

    #[test]
    fn auto_share_matches_exact_game_stems_only() {
        assert!(!is_auto_share_game_exe("Code.exe"));
        assert!(!is_auto_share_game_exe("CODLauncher.exe"));
        assert!(!is_auto_share_game_exe("cs2.exe.exe"));
        assert!(is_auto_share_game_exe("EscapeFromTarkov.exe"));
        assert!(is_auto_share_game_exe("CoD.EXE"));
    }
}
