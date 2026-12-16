//! L1：窗口级后台执行面（Windows）。
//!
//! - 采集：`Windows.Graphics.Capture` 的 `CreateForWindow` + `CreateFreeThreaded`
//!   frame pool，只截指定窗口，不切前台；
//! - 注入：`PostMessageW` 客户区像素坐标（鼠标）与按键消息；UIA 仅用于读取
//!   窗口/元素名称作为观察上下文，不调用 `SetForegroundWindow`；
//! - 非 Windows 构建不编译本文件，`TargetRouter` 会明确报告「未接线」。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use image::ImageEncoder;
use parking_lot::Mutex;
use windows::core::Interface;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetForegroundWindow, GetWindowTextW, IsWindow, PostMessageW, WM_CHAR, WM_KEYDOWN,
    WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_RBUTTONDOWN, WM_RBUTTONUP,
};

use super::target::{
    SeatAction, SeatActionResult, SeatKind, SeatObservation, SeatSession, SeatStartRequest, SeatState,
    SeatStatus, WindowOpener, WindowTarget,
};

/// 进程级 DPI 感知只设置一次；必须在任何窗口/截图调用之前。
static DPI_READY: OnceLock<()> = OnceLock::new();

fn ensure_process_ready() -> Result<(), String> {
    DPI_READY.get_or_init(|| {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
    });
    Ok(())
}

struct WindowCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
}

// 句柄与 COM 指针只在本模块内使用，且统一经 `Mutex` 访问；显式声明线程安全性。
unsafe impl Send for WindowCapture {}
unsafe impl Sync for WindowCapture {}

/// 只针对单个窗口的 L1 执行面。
pub struct WgcWindowSession {
    id: String,
    hwnd: HWND,
    title: Option<String>,
    state: Mutex<SeatState>,
    detail: Mutex<String>,
    capture: Mutex<Option<WindowCapture>>,
    last_capture_ms: Mutex<u128>,
    stop_flag: AtomicBool,
}

// HWND 是裸指针，本身不实现 Send/Sync；会话只在本进程内按 `Mutex` 访问。
unsafe impl Send for WgcWindowSession {}
unsafe impl Sync for WgcWindowSession {}

impl WgcWindowSession {
    pub fn new(target: &WindowTarget) -> Self {
        Self {
            id: format!("window-{}", target.hwnd),
            hwnd: HWND(target.hwnd as *mut core::ffi::c_void),
            title: target.title.clone(),
            state: Mutex::new(SeatState::Stopped),
            detail: Mutex::new(String::new()),
            capture: Mutex::new(None),
            last_capture_ms: Mutex::new(0),
            stop_flag: AtomicBool::new(false),
        }
    }

    fn set_state(&self, state: SeatState, detail: impl Into<String>) {
        *self.state.lock() = state;
        *self.detail.lock() = detail.into();
    }

    fn window_title(&self) -> Option<String> {
        unsafe {
            let mut buf = [0u16; 512];
            let len = GetWindowTextW(self.hwnd, &mut buf) as usize;
            if len == 0 {
                return self.title.clone();
            }
            Some(String::from_utf16_lossy(&buf[..len]))
        }
    }

    /// UIA 读取焦点元素名称，作为“用户看到的界面”上下文；失败不影响截图。
    fn uia_context(&self) -> Option<String> {
        unsafe {
            let uia: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
            let element = uia.ElementFromHandle(self.hwnd).ok()?;
            let name = element.CurrentName().ok()?.to_string();
            if name.trim().is_empty() {
                None
            } else {
                Some(name)
            }
        }
    }

    fn ensure_capture(&self) -> Result<(), String> {
        let mut guard = self.capture.lock();
        if guard.is_some() {
            return Ok(());
        }
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                windows::Win32::Graphics::Direct3D11::D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice 失败: {e}"))?;
        }
        let device: ID3D11Device = device.ok_or("D3D11CreateDevice 未返回设备")?;
        let context: ID3D11DeviceContext =
            context.ok_or("D3D11CreateDevice 未返回上下文")?;
        let dxgi_device: IDXGIDevice = device.cast().map_err(|e| e.to_string())?;
        let inspectable = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device).map_err(|e| e.to_string())?
        };
        let direct_device: IDirect3DDevice = inspectable.cast().map_err(|e| e.to_string())?;

        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| e.to_string())?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForWindow(self.hwnd)
                .map_err(|e| format!("CreateForWindow 失败: {e}"))?
        };
        let size = item.Size().map_err(|e| e.to_string())?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &direct_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("CreateFreeThreaded 失败: {e}"))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession 失败: {e}"))?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        session
            .StartCapture()
            .map_err(|e| format!("StartCapture 失败: {e}"))?;
        *guard = Some(WindowCapture {
            device,
            context,
            pool,
            session,
        });
        Ok(())
    }

    /// 从当前帧池取一帧并编码成 JPEG。窗口最小化/被遮挡时可能超时。
    fn grab(&self, max_width: u32) -> Result<(Vec<u8>, u32, u32), String> {
        self.ensure_capture()?;
        let guard = self.capture.lock();
        let capture = guard.as_ref().ok_or("窗口采集未初始化")?;
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            match capture.pool.TryGetNextFrame() {
                Ok(frame) => {
                    let size = frame.ContentSize().map_err(|e| e.to_string())?;
                    let surface: IDirect3DSurface = frame.Surface().map_err(|e| e.to_string())?;
                    drop(frame);
                    let access: IDirect3DDxgiInterfaceAccess =
                        surface.cast().map_err(|e| e.to_string())?;
                    let texture: ID3D11Texture2D = unsafe {
                        access.GetInterface().map_err(|e: windows::core::Error| e.to_string())?
                    };
                    let jpeg = read_texture_jpeg(
                        &capture.device,
                        &capture.context,
                        &texture,
                        size.Width as u32,
                        size.Height as u32,
                        max_width,
                    )?;
                    return Ok(jpeg);
                }
                Err(_) => {
                    if Instant::now() >= deadline {
                        return Err(
                            "窗口在 1.5s 内没有产生新帧（最小化或被遮挡时应改用前台/其他目标）"
                                .into(),
                        );
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
        }
    }

    fn post(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Result<(), String> {
        unsafe {
            PostMessageW(Some(self.hwnd), msg, wparam, lparam)
                .map_err(|e| format!("向窗口投递消息失败: {e}"))
        }
    }

    fn client_size(&self) -> (u32, u32) {
        unsafe {
            let mut rect = windows::Win32::Foundation::RECT::default();
            if GetClientRect(self.hwnd, &mut rect).is_ok() {
                (
                    (rect.right - rect.left).max(0) as u32,
                    (rect.bottom - rect.top).max(0) as u32,
                )
            } else {
                (0, 0)
            }
        }
    }

    fn click(&self, x: u32, y: u32, button: &str) -> Result<(), String> {
        let (down, up) = match button {
            "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP),
            "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP),
            _ => (WM_LBUTTONDOWN, WM_LBUTTONUP),
        };
        let lparam = LPARAM((((y as isize) & 0xFFFF) << 16) | ((x as isize) & 0xFFFF));
        self.post(WM_MOUSEMOVE, WPARAM(0), lparam)?;
        self.post(down, WPARAM(0x0001), lparam)?;
        self.post(up, WPARAM(0), lparam)
    }

    fn wheel(&self, dy: i32) -> Result<(), String> {
        let delta = (dy * 120) as isize;
        let wparam = WPARAM(((delta as usize) & 0xFFFF) << 16);
        self.post(WM_MOUSEWHEEL, wparam, LPARAM(0))
    }

    fn type_text(&self, text: &str) -> Result<(), String> {
        for unit in text.encode_utf16() {
            self.post(WM_CHAR, WPARAM(unit as usize), LPARAM(1))?;
        }
        Ok(())
    }

    fn press_key(&self, key: &str) -> Result<(), String> {
        let mut parts: Vec<&str> = key.split('+').map(str::trim).collect();
        let Some(last) = parts.pop() else {
            return Err("按键格式无效".into());
        };
        // 组合键：先按下修饰键，再按键，最后反向松开。
        let mut modifiers = Vec::new();
        for part in parts {
            let vk = virtual_key(part).ok_or_else(|| format!("不支持的修饰键: {part}"))?;
            modifiers.push(vk);
        }
        for vk in &modifiers {
            self.post(WM_KEYDOWN, WPARAM(*vk as usize), LPARAM(1))?;
        }
        if let Some(vk) = virtual_key(last) {
            self.post(WM_KEYDOWN, WPARAM(vk as usize), LPARAM(1))?;
            self.post(WM_KEYUP, WPARAM(vk as usize), LPARAM(1))?;
        } else {
            // 单个可打印字符走 WM_CHAR，保留大小写。
            for ch in last.encode_utf16() {
                self.post(WM_CHAR, WPARAM(ch as usize), LPARAM(1))?;
            }
        }
        for vk in modifiers.iter().rev() {
            self.post(WM_KEYUP, WPARAM(*vk as usize), LPARAM(1))?;
        }
        Ok(())
    }
}

/// 虚拟键码映射（覆盖常用命名键与单字符）。
fn virtual_key(name: &str) -> Option<u16> {
    let upper = name.to_ascii_uppercase();
    let vk = match upper.as_str() {
        "ENTER" | "RETURN" => 0x0D,
        "TAB" => 0x09,
        "ESC" | "ESCAPE" => 0x1B,
        "BACKSPACE" => 0x08,
        "DELETE" | "DEL" => 0x2E,
        "SPACE" => 0x20,
        "LEFT" => 0x25,
        "UP" => 0x26,
        "RIGHT" => 0x27,
        "DOWN" => 0x28,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        "CONTROL" | "CTRL" => 0x11,
        "SHIFT" => 0x10,
        "ALT" => 0x12,
        "WIN" | "META" => 0x5B,
        _ => {
            if upper.len() == 1 {
                let ch = upper.as_bytes()[0];
                if ch.is_ascii_alphanumeric() {
                    return Some(ch as u16);
                }
            }
            if let Some(rest) = upper.strip_prefix('F')
                && let Ok(n) = rest.parse::<u16>()
                && (1..=12).contains(&n)
            {
                return Some(0x70 + n - 1);
            }
            return None;
        }
    };
    Some(vk)
}

/// D3D11 纹理 → 暂存纹理 → CPU → RGB → JPEG。
fn read_texture_jpeg(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
    max_width: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    if width == 0 || height == 0 {
        return Err("窗口尺寸为 0".into());
    }
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;

    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("创建暂存纹理失败: {e}"))?;
    }
    let staging = staging.ok_or("创建暂存纹理失败")?;
    unsafe {
        context.CopyResource(&staging, texture);
    }
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("映射纹理失败: {e}"))?;
    }
    let pitch = mapped.RowPitch as usize;
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    unsafe {
        let src = mapped.pData as *const u8;
        for row in 0..height as usize {
            let line = src.add(row * pitch);
            for col in 0..width as usize {
                let px = line.add(col * 4);
                rgb.push(*px.add(2));
                rgb.push(*px.add(1));
                rgb.push(*px);
            }
        }
        context.Unmap(&staging, 0);
    }

    let image = image::RgbImage::from_raw(width, height, rgb).ok_or("构造图像失败")?;
    let image = if max_width > 0 && width > max_width {
        let ratio = max_width as f32 / width as f32;
        let target_h = (height as f32 * ratio).max(1.0) as u32;
        image::imageops::resize(
            &image,
            max_width,
            target_h,
            image::imageops::FilterType::Triangle,
        )
    } else {
        image
    };
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 72);
    encoder
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("JPEG 编码失败: {e}"))?;
    // 返回编码后的尺寸，保证 rb_screenshot 的宽高与实际图片一致。
    Ok((out, image.width(), image.height()))
}

#[async_trait]
impl SeatSession for WgcWindowSession {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> SeatKind {
        SeatKind::Window
    }

    fn status(&self) -> SeatStatus {
        unsafe {
            if !IsWindow(Some(self.hwnd)).as_bool() {
                return SeatStatus {
                    id: self.id.clone(),
                    kind: SeatKind::Window,
                    state: SeatState::Failed,
                    session_id: None,
                    user_visible: true,
                    detail: "目标窗口已关闭".into(),
                };
            }
        }
        SeatStatus {
            id: self.id.clone(),
            kind: SeatKind::Window,
            state: *self.state.lock(),
            session_id: None,
            user_visible: true,
            detail: self.detail.lock().clone(),
        }
    }

    async fn start(&self, _request: SeatStartRequest) -> Result<SeatStatus, String> {
        ensure_process_ready()?;
        unsafe {
            if !IsWindow(Some(self.hwnd)).as_bool() {
                self.set_state(SeatState::Failed, "目标窗口已关闭");
                return Err("目标窗口已关闭".into());
            }
        }
        self.stop_flag.store(false, Ordering::SeqCst);
        self.set_state(SeatState::Starting, "正在初始化 WGC 窗口采集");
        match self.ensure_capture() {
            Ok(()) => {
                let title = self.window_title().unwrap_or_default();
                self.set_state(SeatState::Ready, format!("WGC 窗口采集已就绪: {title}"));
                Ok(self.status())
            }
            Err(e) => {
                self.set_state(SeatState::Failed, format!("WGC 初始化失败: {e}"));
                Err(format!("WGC 初始化失败: {e}"))
            }
        }
    }

    async fn stop(&self) -> Result<(), String> {
        self.stop_flag.store(true, Ordering::SeqCst);
        let mut guard = self.capture.lock();
        if let Some(capture) = guard.take() {
            let _ = capture.session.Close();
            let _ = capture.pool.Close();
        }
        drop(guard);
        self.set_state(SeatState::Stopped, "窗口采集已停止");
        Ok(())
    }

    async fn observe(&self, max_width: u32) -> Result<SeatObservation, String> {
        ensure_process_ready()?;
        let (jpeg, width, height) = self.grab(max_width)?;
        let mut observation = SeatObservation {
            capture_id: uuid::Uuid::new_v4().simple().to_string(),
            width,
            height,
            mime: "image/jpeg".into(),
            image_base64: None,
            active_window: self.uia_context(),
        };
        observation.image_base64 = Some(base64_encode(&jpeg));
        *self.last_capture_ms.lock() = now_ms() as u128;
        Ok(observation)
    }

    async fn act(&self, action: SeatAction) -> Result<SeatActionResult, String> {
        ensure_process_ready()?;
        let (width, height) = self.client_size();
        let detail = match &action {
            SeatAction::Click { x, y, button } => {
                self.check_bounds(*x, *y, width, height)?;
                self.click(*x, *y, button)?;
                format!("PostMessage 点击 ({x}, {y}) {button}")
            }
            SeatAction::Move { x, y } => {
                self.check_bounds(*x, *y, width, height)?;
                let lparam = LPARAM((((*y as isize) & 0xFFFF) << 16) | ((*x as isize) & 0xFFFF));
                self.post(WM_MOUSEMOVE, WPARAM(0), lparam)?;
                format!("PostMessage 移动到 ({x}, {y})")
            }
            SeatAction::Scroll { dy } => {
                self.wheel(*dy)?;
                format!("PostMessage 滚轮 {dy}")
            }
            SeatAction::Type { text } => {
                self.type_text(text)?;
                format!("PostMessage 输入 {} 个字符", text.chars().count())
            }
            SeatAction::Key { key } => {
                self.press_key(key)?;
                format!("PostMessage 按键 {key}")
            }
            SeatAction::Wait { ms } => {
                tokio::time::sleep(Duration::from_millis((*ms).min(5000))).await;
                format!("等待 {ms}ms")
            }
            SeatAction::Exec { .. } => {
                return Err(
                    "窗口执行面不支持 rb_exec（无法在目标窗口内启动进程）；请切换到 Seat 或前台目标"
                        .into(),
                );
            }
        };
        Ok(SeatActionResult { ok: true, detail })
    }
}

impl WgcWindowSession {
    fn check_bounds(&self, x: u32, y: u32, width: u32, height: u32) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Err("窗口客户区尺寸为 0，无法换算坐标".into());
        }
        if x >= width || y >= height {
            return Err(format!(
                "坐标 ({x}, {y}) 超出窗口客户区 {width}x{height}；请使用最近一次截图坐标"
            ));
        }
        Ok(())
    }
}

/// L1 窗口工厂：把 `ExecutionTarget::Window` 变成可用的 `SeatSession`。
pub struct WgcWindowOpener;

impl WindowOpener for WgcWindowOpener {
    fn open(&self, target: &WindowTarget) -> Result<Arc<dyn SeatSession>, String> {
        ensure_process_ready()?;
        let hwnd = HWND(target.hwnd as *mut core::ffi::c_void);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Err(format!("窗口 hwnd={} 不存在或已关闭", target.hwnd));
            }
        }
        Ok(Arc::new(WgcWindowSession::new(target)))
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 供会话层判断窗口是否仍在前台（仅用于审计，不会主动切换前台）。
pub fn is_foreground(hwnd: u64) -> bool {
    unsafe { GetForegroundWindow() == HWND(hwnd as *mut core::ffi::c_void) }
}
