//! L2：Child Session 后台执行面（Windows）。
//!
//! 思路：`WTSEnableChildSessions` + `WTSGetChildSessionId` 拿到子会话，用该会话的
//! 用户令牌 `CreateProcessAsUserW` 启动本程序的 `--seat-helper` 进程（桌面
//! `winsta0\default`），主控端与 helper 通过命名管道交换截图/输入指令。
//! 子会话不挂在用户控制台上，因此不会占用被控端前台；`ConnectToChildSession`
//! 不是公开 SDK，所以这里用「进程 + 管道」代替。
//!
//! 注意：同一用户令牌启动的进程不是安全沙箱，权限边界仍由 Task Grant 与审批控制。

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Arc;

use async_trait::async_trait;
use image::ImageEncoder;
use parking_lot::Mutex;
use serde_json::{Value, json};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, HWND, LPARAM, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TOKEN_ALL_ACCESS, TokenPrimary,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::Environment::CreateEnvironmentBlock;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::{
    WTSEnableChildSessions, WTSGetChildSessionId, WTSQueryUserToken,
};
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MOUSEINPUT, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
    MOUSE_EVENT_FLAGS, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SetCursorPos};
use windows::core::{PCWSTR, PWSTR};

use super::target::{
    SeatAction, SeatActionResult, SeatKind, SeatObservation, SeatSession, SeatStartRequest,
    SeatState, SeatStatus, TargetRouter,
};

const PER_MONITOR_AWARE: i32 = 0;

/// Child Session 后台执行面。构造时不调用系统 API，`start()` 才真正建会话。
pub struct ChildSessionSeat {
    id: String,
    state: Mutex<SeatState>,
    detail: Mutex<String>,
    inner: Mutex<Option<ChildSession>>,
}

unsafe impl Send for ChildSessionSeat {}
unsafe impl Sync for ChildSessionSeat {}

struct ChildSession {
    session_id: u32,
    pipe: HANDLE,
    process: HANDLE,
    process_id: u32,
}

// HANDLE 在 windows-rs 0.62 中是裸指针；句柄只在 `Mutex` 保护下使用。
unsafe impl Send for ChildSession {}
unsafe impl Sync for ChildSession {}

impl Default for ChildSessionSeat {
    fn default() -> Self {
        Self::new()
    }
}

impl ChildSessionSeat {
    pub fn new() -> Self {
        Self {
            id: "child-session".into(),
            state: Mutex::new(SeatState::Stopped),
            detail: Mutex::new(String::new()),
            inner: Mutex::new(None),
        }
    }

    fn set_state(&self, state: SeatState, detail: impl Into<String>) {
        *self.state.lock() = state;
        *self.detail.lock() = detail.into();
    }

    fn spawn_child_session(&self) -> Result<ChildSession, String> {
        unsafe {
            // 1) 打开子会话；Windows 11 22H2+ 才支持，失败时明确报错。
            let _ = WTSEnableChildSessions(true);
            let mut session_id = 0u32;
            if !WTSGetChildSessionId(&mut session_id).as_bool() {
                return Err(
                    "WTSGetChildSessionId 失败（系统不支持 Child Sessions，需要 Windows 11 22H2+）"
                        .into(),
                );
            }
            if session_id == 0 {
                return Err("系统未创建子会话（Child Sessions 已启用但没有可用子会话）".into());
            }

            // 2) 取子会话用户令牌并复制成主令牌。
            let mut user_token = HANDLE::default();
            WTSQueryUserToken(session_id, &mut user_token)
                .map_err(|e| format!("WTSQueryUserToken 失败: {e}"))?;
            let mut primary = HANDLE::default();
            let duplicated = DuplicateTokenEx(
                user_token,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary,
            );
            let _ = CloseHandle(user_token);
            duplicated.map_err(|e| format!("DuplicateTokenEx 失败: {e}"))?;

            // 3) 环境块 + 命名管道。
            let mut env: *mut c_void = std::ptr::null_mut();
            let _ = CreateEnvironmentBlock(&mut env, Some(primary), false);
            let pipe_name = format!(
                r"\\.\pipe\rebleach-seat-{}",
                uuid::Uuid::new_v4().simple()
            );
            let pipe_name_w = wide(&pipe_name);
            let pipe = CreateNamedPipeW(
                PCWSTR(pipe_name_w.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                1 << 20,
                1 << 20,
                0,
                None,
            );
            if pipe.is_invalid() {
                let _ = CloseHandle(primary);
                return Err("CreateNamedPipeW 失败（管道名冲突或权限不足）".into());
            }

            // 4) 在子会话桌面启动 helper。
            let exe = std::env::current_exe().map_err(|e| format!("定位程序路径失败: {e}"))?;
            let mut command_line = wide(&format!(
                "\"{}\" --seat-helper {}",
                exe.display(),
                pipe_name
            ));
            let desktop = wide("winsta0\\default");
            let startup = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_ptr() as *mut u16),
                ..Default::default()
            };
            let mut info = PROCESS_INFORMATION::default();
            let created = CreateProcessAsUserW(
                Some(primary),
                PCWSTR::null(),
                Some(PWSTR(command_line.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_UNICODE_ENVIRONMENT,
                Some(env),
                PCWSTR::null(),
                &startup,
                &mut info,
            );
            let _ = CloseHandle(primary);
            if let Err(e) = created {
                let _ = CloseHandle(pipe);
                return Err(format!("CreateProcessAsUserW 失败: {e}"));
            }
            let _ = CloseHandle(info.hThread);

            // 5) 等 helper 连上管道。
            if let Err(e) = ConnectNamedPipe(pipe, None) {
                let code = windows::Win32::Foundation::GetLastError();
                if code != ERROR_PIPE_CONNECTED {
                    let _ = CloseHandle(info.hProcess);
                    let _ = CloseHandle(pipe);
                    return Err(format!("ConnectNamedPipe 失败: {e}"));
                }
            }

            Ok(ChildSession {
                session_id,
                pipe,
                process: info.hProcess,
                process_id: info.dwProcessId,
            })
        }
    }
}

#[async_trait]
impl SeatSession for ChildSessionSeat {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> SeatKind {
        SeatKind::ChildSession
    }

    fn status(&self) -> SeatStatus {
        let inner = self.inner.lock();
        SeatStatus {
            id: self.id.clone(),
            kind: SeatKind::ChildSession,
            state: *self.state.lock(),
            session_id: inner.as_ref().map(|cs| cs.session_id),
            user_visible: false,
            detail: self.detail.lock().clone(),
        }
    }

    async fn start(&self, _request: SeatStartRequest) -> Result<SeatStatus, String> {
        if self.inner.lock().is_some() {
            return Ok(self.status());
        }
        self.set_state(SeatState::Starting, "正在创建子会话 helper");
        match self.spawn_child_session() {
            Ok(child) => {
                let detail = format!(
                    "子会话 #{} 已就绪（helper pid {}）",
                    child.session_id, child.process_id
                );
                let session_id = child.session_id;
                *self.inner.lock() = Some(child);
                self.set_state(SeatState::Ready, detail);
                Ok(SeatStatus {
                    id: self.id.clone(),
                    kind: SeatKind::ChildSession,
                    state: SeatState::Ready,
                    session_id: Some(session_id),
                    user_visible: false,
                    detail: self.detail.lock().clone(),
                })
            }
            Err(e) => {
                self.set_state(SeatState::Failed, e.clone());
                Err(e)
            }
        }
    }

    async fn stop(&self) -> Result<(), String> {
        let child = self.inner.lock().take();
        if let Some(child) = child {
            // 先请 helper 自行退出，再强制结束兜底。
            let _ = write_message(child.pipe, &json!({ "op": "shutdown" }));
            unsafe {
                WaitForSingleObject(child.process, 3000);
                let _ = TerminateProcess(child.process, 0);
                let _ = CloseHandle(child.process);
                let _ = CloseHandle(child.pipe);
            }
        }
        self.set_state(SeatState::Stopped, "子会话已停止");
        Ok(())
    }

    async fn observe(&self, max_width: u32) -> Result<SeatObservation, String> {
        let request = json!({ "op": "observe", "max_width": max_width });
        let response = self.call(&request)?;
        let capture = response
            .get("capture")
            .ok_or_else(|| format!("Seat helper 返回缺少 capture: {response}"))?;
        let _ = PER_MONITOR_AWARE;
        Ok(SeatObservation {
            capture_id: capture
                .get("capture_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            width: capture.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
            height: capture.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
            mime: capture
                .get("mime")
                .and_then(Value::as_str)
                .unwrap_or("image/jpeg")
                .to_string(),
            image_base64: capture
                .get("image_base64")
                .and_then(Value::as_str)
                .map(str::to_string),
            active_window: capture
                .get("active_window")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    async fn act(&self, action: SeatAction) -> Result<SeatActionResult, String> {
        let action = serde_json::to_value(&action).map_err(|e| e.to_string())?;
        let response = self.call(&json!({ "op": "act", "action": action }))?;
        Ok(SeatActionResult {
            ok: response.get("ok").and_then(Value::as_bool).unwrap_or(false),
            detail: response
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
    }
}

impl ChildSessionSeat {
    fn call(&self, request: &Value) -> Result<Value, String> {
        let guard = self.inner.lock();
        let child = guard.as_ref().ok_or("子会话尚未启动，请先调用 rb_seat_start")?;
        if *self.state.lock() != SeatState::Ready {
            return Err("子会话不在 Ready 状态".into());
        }
        write_message(child.pipe, request)?;
        let response = read_message(child.pipe)?
            .ok_or("Seat helper 连接已断开，请重新启动 Seat")?;
        if let Some(error) = response.get("error").and_then(Value::as_str) {
            return Err(error.to_string());
        }
        Ok(response)
    }
}

/// 平台入口：L2 Seat + L1 窗口工厂。
pub fn router() -> TargetRouter {
    TargetRouter::new(Some(Arc::new(ChildSessionSeat::new())))
        .with_window_opener(Arc::new(super::windows_l1::WgcWindowOpener))
}

/// `--seat-helper <pipe>` 入口：在子会话里运行，负责截图与输入。
pub fn run_helper(pipe_name: &str) -> Result<(), String> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let name = wide(pipe_name);
    let pipe = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .map_err(|e| format!("连接主控端管道失败: {e}"))?
    };
    loop {
        let Some(request) = read_message(pipe)? else {
            break;
        };
        let op = request.get("op").and_then(Value::as_str).unwrap_or("");
        let response = match op {
            "observe" => {
                let max_width = request
                    .get("max_width")
                    .and_then(Value::as_u64)
                    .unwrap_or(1280) as u32;
                capture_screen(max_width)
            }
            "act" => act_in_session(&request),
            "shutdown" => {
                let _ = write_message(pipe, &json!({ "ok": true }));
                break;
            }
            other => Err(format!("未知 Seat 操作: {other}")),
        };
        write_message(
            pipe,
            &match response {
                Ok(value) => value,
                Err(error) => json!({ "ok": false, "error": error }),
            },
        )?;
    }
    unsafe {
        let _ = CloseHandle(pipe);
    }
    Ok(())
}

/// 子会话里没有 WGC 可用，用 GDI 抓整屏（子会话自己的桌面）。
fn capture_screen(max_width: u32) -> Result<Value, String> {
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err("GetDC 失败".into());
        }
        let width = GetSystemMetrics(SM_CXSCREEN);
        let height = GetSystemMetrics(SM_CYSCREEN);
        if width <= 0 || height <= 0 {
            let _ = ReleaseDC(None, screen);
            return Err("子会话桌面尺寸无效".into());
        }
        let mem = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let old = SelectObject(mem, bitmap.into());
        let blt = BitBlt(mem, 0, 0, width, height, Some(screen), 0, 0, SRCCOPY);

        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        // 负高度 = 自上而下，避免逐行翻转。
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB.0;
        let mut buffer = vec![0u8; (width as usize) * (height as usize) * 4];
        let lines = if blt.is_ok() {
            GetDIBits(
                mem,
                bitmap,
                0,
                height as u32,
                Some(buffer.as_mut_ptr() as *mut c_void),
                &mut info,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        SelectObject(mem, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);

        if lines == 0 {
            return Err("GetDIBits 失败".into());
        }

        let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for px in buffer.chunks_exact(4) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        let image = image::RgbImage::from_raw(width as u32, height as u32, rgb)
            .ok_or("构造图像失败")?;
        let image = if max_width > 0 && image.width() > max_width {
            let ratio = max_width as f32 / image.width() as f32;
            let target_h = (image.height() as f32 * ratio).max(1.0) as u32;
            image::imageops::resize(
                &image,
                max_width,
                target_h,
                image::imageops::FilterType::Triangle,
            )
        } else {
            image
        };
        let mut jpeg = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 72);
        encoder
            .write_image(
                image.as_raw(),
                image.width(),
                image.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("JPEG 编码失败: {e}"))?;
        use base64::Engine;
        Ok(json!({
            "ok": true,
            "capture": {
                "capture_id": uuid::Uuid::new_v4().simple().to_string(),
                "width": image.width(),
                "height": image.height(),
                "mime": "image/jpeg",
                "image_base64": base64::engine::general_purpose::STANDARD.encode(&jpeg),
                "active_window": Value::Null,
            }
        }))
    }
}

/// 子会话里的输入注入：SendInput 只影响子会话的输入队列。
fn act_in_session(request: &Value) -> Result<Value, String> {
    let action = request
        .get("action")
        .ok_or("缺少 action")?;
    let kind = action
        .get("action")
        .and_then(Value::as_str)
        .ok_or("缺少 action.action")?;
    match kind {
        "click" => {
            let x = action.get("x").and_then(Value::as_u64).unwrap_or(0) as i32;
            let y = action.get("y").and_then(Value::as_u64).unwrap_or(0) as i32;
            let button = action
                .get("button")
                .and_then(Value::as_str)
                .unwrap_or("left");
            unsafe {
                let _ = SetCursorPos(x, y);
            }
            let (down, up) = match button {
                "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            };
            send_mouse(down, 0)?;
            send_mouse(up, 0)?;
            Ok(json!({ "ok": true, "detail": format!("子会话点击 ({x}, {y}) {button}") }))
        }
        "move" => {
            let x = action.get("x").and_then(Value::as_u64).unwrap_or(0) as i32;
            let y = action.get("y").and_then(Value::as_u64).unwrap_or(0) as i32;
            unsafe {
                SetCursorPos(x, y).map_err(|e| format!("SetCursorPos 失败: {e}"))?;
            }
            Ok(json!({ "ok": true, "detail": format!("子会话移动到 ({x}, {y})") }))
        }
        "scroll" => {
            let dy = action.get("dy").and_then(Value::as_i64).unwrap_or(0) as i32;
            send_mouse(MOUSEEVENTF_WHEEL, dy * 120)?;
            Ok(json!({ "ok": true, "detail": format!("子会话滚轮 {dy}") }))
        }
        "type" => {
            let text = action
                .get("text")
                .and_then(Value::as_str)
                .ok_or("缺少 text")?;
            send_unicode(text)?;
            Ok(json!({ "ok": true, "detail": format!("子会话输入 {} 个字符", text.chars().count()) }))
        }
        "key" => {
            let key = action.get("key").and_then(Value::as_str).ok_or("缺少 key")?;
            send_shortcut(key)?;
            Ok(json!({ "ok": true, "detail": format!("子会话按键 {key}") }))
        }
        "wait" => {
            let ms = action.get("ms").and_then(Value::as_u64).unwrap_or(500).min(5000);
            std::thread::sleep(std::time::Duration::from_millis(ms));
            Ok(json!({ "ok": true, "detail": format!("子会话等待 {ms}ms") }))
        }
        "exec" => {
            let command = action
                .get("command")
                .and_then(Value::as_str)
                .ok_or("缺少 command")?;
            let timeout_secs = action
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(30)
                .clamp(1, 120);
            let output = run_in_session(command, timeout_secs)?;
            Ok(json!({ "ok": true, "detail": output }))
        }
        other => Err(format!("未知 Seat 动作: {other}")),
    }
}

/// 在子会话里执行命令：helper 进程本身就在子会话，子进程自然继承该会话。
fn run_in_session(command: &str, timeout_secs: u64) -> Result<String, String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("cmd")
        .args(["/C", command])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动命令失败: {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child
                    .wait_with_output()
                    .map_err(|e| format!("读取命令输出失败: {e}"))?;
                let mut text = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.trim().is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str("[stderr]\n");
                    text.push_str(&stderr);
                }
                return Ok(text);
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    return Err(format!("命令超时（{timeout_secs}s）"));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(format!("等待命令失败: {e}")),
        }
    }
}

fn send_mouse(flags: MOUSE_EVENT_FLAGS, data: i32) -> Result<(), String> {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    if sent == 1 {
        Ok(())
    } else {
        Err("SendInput（鼠标）失败".into())
    }
}

fn send_unicode(text: &str) -> Result<(), String> {
    let mut inputs = Vec::new();
    for unit in text.encode_utf16() {
        let down = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: Default::default(),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let up = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: Default::default(),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        inputs.push(down);
        inputs.push(up);
    }
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err("SendInput（文本）失败".into())
    }
}

fn send_shortcut(key: &str) -> Result<(), String> {
    let mut parts: Vec<&str> = key.split('+').map(str::trim).collect();
    let Some(last) = parts.pop() else {
        return Err("按键格式无效".into());
    };
    let mut modifiers = Vec::new();
    for part in parts {
        modifiers.push(
            virtual_key(part).ok_or_else(|| format!("不支持的修饰键: {part}"))?,
        );
    }
    let mut inputs = Vec::new();
    for vk in &modifiers {
        inputs.push(key_input(*vk, false));
    }
    match virtual_key(last) {
        Some(vk) => {
            inputs.push(key_input(vk, false));
            inputs.push(key_input(vk, true));
        }
        None => return send_unicode(last),
    }
    for vk in modifiers.iter().rev() {
        inputs.push(key_input(*vk, true));
    }
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err("SendInput（按键）失败".into())
    }
}

fn key_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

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

fn write_message(pipe: HANDLE, value: &Value) -> Result<(), String> {
    let data = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    let len = (data.len() as u32).to_le_bytes();
    unsafe {
        write_all(pipe, &len)?;
        write_all(pipe, &data)?;
    }
    Ok(())
}

unsafe fn write_all(pipe: HANDLE, buf: &[u8]) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let mut written = 0u32;
        unsafe {
            WriteFile(pipe, Some(&buf[offset..]), Some(&mut written), None)
                .map_err(|e| format!("管道写入失败: {e}"))?;
        }
        if written == 0 {
            return Err("管道写入 0 字节".into());
        }
        offset += written as usize;
    }
    Ok(())
}

fn read_message(pipe: HANDLE) -> Result<Option<Value>, String> {
    let mut len = [0u8; 4];
    if !read_exact(pipe, &mut len)? {
        return Ok(None);
    }
    let size = u32::from_le_bytes(len) as usize;
    if size == 0 || size > 8 * 1024 * 1024 {
        return Err(format!("Seat 消息长度异常: {size}"));
    }
    let mut buf = vec![0u8; size];
    if !read_exact(pipe, &mut buf)? {
        return Ok(None);
    }
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| format!("Seat 消息解析失败: {e}"))
}

fn read_exact(pipe: HANDLE, buf: &mut [u8]) -> Result<bool, String> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let mut read = 0u32;
        let result = unsafe { ReadFile(pipe, Some(&mut buf[offset..]), Some(&mut read), None) };
        if result.is_err() {
            // 管道关闭视为 EOF，而不是致命错误。
            return Ok(false);
        }
        if read == 0 {
            return Ok(false);
        }
        offset += read as usize;
    }
    Ok(true)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[allow(dead_code)]
fn assert_handle(_: HWND, _: LPARAM, _: WPARAM, _: HDC, _: INPUT) {}
