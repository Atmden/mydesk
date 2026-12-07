//! Screen capture: DXGI Desktop Duplication with a GDI fallback, plus cursor overlay.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use mydesk_core::platform::{Frame, ScreenCapturer};
use mydesk_core::proto::messages::{DisplayInfo, ALL_MONITORS};
use tracing::{debug, info, warn};
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HMODULE, LPARAM, POINT, RECT, TRUE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING, MONITORINFOF_PRIMARY,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::desktop::sync_thread_desktop;
use crate::from_wide;

const DXGI_RETRY: Duration = Duration::from_secs(5);

struct Monitor {
    info: DisplayInfo,
    device: String,
}

enum Backend {
    Dxgi(DxgiCapture),
    Gdi(GdiCapture),
}

enum CaptureError {
    /// Desktop switch, mode change, fullscreen app... recreate the backend.
    AccessLost,
    Other(anyhow::Error),
}

impl From<windows::core::Error> for CaptureError {
    fn from(e: windows::core::Error) -> Self {
        CaptureError::Other(e.into())
    }
}

pub struct WinCapturer {
    monitors: Vec<Monitor>,
    index: usize,
    backend: Option<Backend>,
    /// DXGI is retried after this moment (it fails e.g. on the UAC desktop without SYSTEM).
    dxgi_retry_at: Option<Instant>,
    /// Last frame without the cursor overlay.
    clean: Option<Frame>,
    cursor: Option<(i32, i32)>,
}

impl WinCapturer {
    pub fn new() -> Self {
        Self {
            monitors: Vec::new(),
            index: 0,
            backend: None,
            dxgi_retry_at: None,
            clean: None,
            cursor: None,
        }
    }

    fn monitor(&self) -> Result<&Monitor> {
        self.monitors
            .get(self.index)
            .ok_or_else(|| anyhow!("monitor {} not found", self.index))
    }

    fn create_backend(&mut self) -> Result<Backend> {
        let (device, info) = {
            let m = self.monitor()?;
            (m.device.clone(), m.info.clone())
        };
        // The whole virtual desktop spans several DXGI outputs: GDI captures it at once.
        let dxgi_allowed =
            !device.is_empty() && self.dxgi_retry_at.is_none_or(|t| Instant::now() >= t);
        if dxgi_allowed {
            match DxgiCapture::new(&device) {
                Ok(d) => {
                    info!(device = %device, "using DXGI desktop duplication");
                    return Ok(Backend::Dxgi(d));
                }
                Err(e) => {
                    warn!("DXGI unavailable ({e:#}), falling back to GDI");
                    self.dxgi_retry_at = Some(Instant::now() + DXGI_RETRY);
                }
            }
        }
        Ok(Backend::Gdi(GdiCapture {
            x: info.x,
            y: info.y,
            width: info.width,
            height: info.height,
        }))
    }
}

impl ScreenCapturer for WinCapturer {
    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        sync_thread_desktop();
        self.monitors = enumerate_monitors();
        if self.monitors.is_empty() {
            bail!("no monitors found");
        }
        if self.monitors.len() > 1 {
            self.monitors.push(all_monitors());
        }
        Ok(self.monitors.iter().map(|m| m.info.clone()).collect())
    }

    fn select(&mut self, index: usize) -> Result<()> {
        if index >= self.monitors.len() {
            bail!("invalid monitor index");
        }
        self.index = index;
        self.backend = None;
        self.dxgi_retry_at = None;
        self.clean = None;
        Ok(())
    }

    fn capture(&mut self, timeout_ms: u32) -> Result<Option<Frame>> {
        if sync_thread_desktop() {
            debug!("input desktop changed");
            self.backend = None;
        }
        // Periodically leave GDI to see whether DXGI works again.
        if matches!(self.backend, Some(Backend::Gdi(_)))
            && self.dxgi_retry_at.is_some_and(|t| Instant::now() >= t)
        {
            self.backend = None;
        }
        if self.backend.is_none() {
            self.backend = Some(self.create_backend()?);
        }
        let result = match self.backend.as_mut().expect("backend set") {
            Backend::Dxgi(d) => d.capture(timeout_ms),
            Backend::Gdi(g) => g.capture().map(Some),
        };
        let new_frame = match result {
            Ok(f) => f,
            Err(CaptureError::AccessLost) => {
                self.backend = None;
                std::thread::sleep(Duration::from_millis(50));
                None
            }
            Err(CaptureError::Other(e)) => {
                if matches!(self.backend, Some(Backend::Dxgi(_))) {
                    warn!("DXGI capture failed ({e:#}), switching to GDI");
                    self.dxgi_retry_at = Some(Instant::now() + DXGI_RETRY);
                    self.backend = None;
                    None
                } else {
                    return Err(e);
                }
            }
        };

        let origin = {
            let m = self.monitor()?;
            (m.info.x, m.info.y)
        };
        let cursor = cursor_position().map(|(x, y)| (x - origin.0, y - origin.1));
        let cursor_moved = cursor != self.cursor;
        match new_frame {
            Some(f) => self.clean = Some(f),
            None if cursor_moved && self.clean.is_some() => {}
            None => return Ok(None),
        }
        self.cursor = cursor;
        let mut frame = self.clean.clone().expect("clean frame present");
        if let Some((x, y)) = cursor {
            draw_cursor(&mut frame, x, y);
        }
        Ok(Some(frame))
    }
}

fn enumerate_monitors() -> Vec<Monitor> {
    unsafe extern "system" fn callback(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let monitors = &mut *(data.0 as *mut Vec<Monitor>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut MONITORINFO).as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let device = from_wide(&info.szDevice);
            monitors.push(Monitor {
                info: DisplayInfo {
                    name: device.trim_start_matches("\\\\.\\").to_string(),
                    x: r.left,
                    y: r.top,
                    width: (r.right - r.left) as u32,
                    height: (r.bottom - r.top) as u32,
                    primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                },
                device,
            });
        }
        TRUE
    }
    let mut monitors: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM(&mut monitors as *mut Vec<Monitor> as isize),
        );
    }
    monitors
}

/// Pseudo-monitor covering the whole virtual desktop (all monitors at once).
fn all_monitors() -> Monitor {
    let (x, y, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    Monitor {
        info: DisplayInfo {
            name: ALL_MONITORS.into(),
            x,
            y,
            width: w.max(1) as u32,
            height: h.max(1) as u32,
            primary: false,
        },
        device: String::new(),
    }
}

fn cursor_position() -> Option<(i32, i32)> {
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut ci).ok()? };
    if ci.flags.0 & CURSOR_SHOWING.0 == 0 {
        return None;
    }
    let POINT { x, y } = ci.ptScreenPos;
    Some((x, y))
}

/// Classic arrow; 'X' = black outline, '.' = white fill.
const ARROW: [&str; 19] = [
    "X           ",
    "XX          ",
    "X.X         ",
    "X..X        ",
    "X...X       ",
    "X....X      ",
    "X.....X     ",
    "X......X    ",
    "X.......X   ",
    "X........X  ",
    "X.........X ",
    "X......XXXXX",
    "X...X..X    ",
    "X..XX..X    ",
    "X.X  X..X   ",
    "XX   X..X   ",
    "X     X..X  ",
    "      X..X  ",
    "       XX   ",
];

fn draw_cursor(frame: &mut Frame, cx: i32, cy: i32) {
    for (dy, row) in ARROW.iter().enumerate() {
        for (dx, c) in row.bytes().enumerate() {
            let color = match c {
                b'X' => [0, 0, 0, 255],
                b'.' => [255, 255, 255, 255],
                _ => continue,
            };
            let (x, y) = (cx + dx as i32, cy + dy as i32);
            if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
                continue;
            }
            let i = y as usize * frame.stride + x as usize * 4;
            frame.data[i..i + 4].copy_from_slice(&color);
        }
    }
}

struct DxgiCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl DxgiCapture {
    fn new(device_name: &str) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut ai = 0;
            while let Ok(adapter) = factory.EnumAdapters1(ai) {
                ai += 1;
                let mut oi = 0;
                while let Ok(output) = adapter.EnumOutputs(oi) {
                    oi += 1;
                    let desc = output.GetDesc()?;
                    if from_wide(&desc.DeviceName) != device_name {
                        continue;
                    }
                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )?;
                    let device = device.ok_or_else(|| anyhow!("no D3D11 device"))?;
                    let context = context.ok_or_else(|| anyhow!("no D3D11 context"))?;
                    let output1: IDXGIOutput1 = output.cast()?;
                    let dup = output1.DuplicateOutput(&device)?;
                    return Ok(Self {
                        device,
                        context,
                        dup,
                        staging: None,
                    });
                }
            }
            bail!("DXGI output {device_name} not found")
        }
    }

    fn capture(&mut self, timeout_ms: u32) -> std::result::Result<Option<Frame>, CaptureError> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            if let Err(e) = self
                .dup
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
            {
                return if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    Ok(None)
                } else if e.code() == DXGI_ERROR_ACCESS_LOST {
                    Err(CaptureError::AccessLost)
                } else {
                    Err(e.into())
                };
            }
            let result = self.copy_frame(&info, resource);
            let _ = self.dup.ReleaseFrame();
            result
        }
    }

    unsafe fn copy_frame(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
    ) -> std::result::Result<Option<Frame>, CaptureError> {
        // Pointer-only update: the image did not change.
        if info.LastPresentTime == 0 {
            return Ok(None);
        }
        let Some(resource) = resource else {
            return Ok(None);
        };
        let texture: ID3D11Texture2D = resource.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let (w, h) = (desc.Width, desc.Height);

        let need_new = !matches!(&self.staging, Some((_, sw, sh)) if *sw == w && *sh == h);
        if need_new {
            let sdesc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&sdesc, None, Some(&mut staging))?;
            let staging = staging.ok_or_else(|| CaptureError::Other(anyhow!("no staging")))?;
            self.staging = Some((staging, w, h));
        }
        let (staging, _, _) = self.staging.as_ref().expect("staging created");
        self.context.CopyResource(staging, &texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let row = w as usize * 4;
        let mut data = vec![0u8; row * h as usize];
        let src = mapped.pData as *const u8;
        for y in 0..h as usize {
            std::ptr::copy_nonoverlapping(
                src.add(y * mapped.RowPitch as usize),
                data.as_mut_ptr().add(y * row),
                row,
            );
        }
        self.context.Unmap(staging, 0);
        Ok(Some(Frame {
            width: w,
            height: h,
            stride: row,
            data,
        }))
    }
}

struct GdiCapture {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl GdiCapture {
    fn capture(&mut self) -> std::result::Result<Frame, CaptureError> {
        let (w, h) = (self.width as i32, self.height as i32);
        let mut data = vec![0u8; (w * h * 4) as usize];
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err(CaptureError::AccessLost);
            }
            let mem = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp);
            let blt = BitBlt(
                mem,
                0,
                0,
                w,
                h,
                screen,
                self.x,
                self.y,
                SRCCOPY | CAPTUREBLT,
            );
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let lines = GetDIBits(
                mem,
                bmp,
                0,
                h as u32,
                Some(data.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            SelectObject(mem, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            if blt.is_err() || lines == 0 {
                return Err(CaptureError::AccessLost);
            }
        }
        for px in data.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        Ok(Frame {
            width: self.width,
            height: self.height,
            stride: self.width as usize * 4,
            data,
        })
    }
}
