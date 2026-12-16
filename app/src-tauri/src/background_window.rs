// L1 后台控制 PoC：窗口级采集 + 窗口消息注入（不抬窗、不移动指针）
//
// 目标场景：AI 智能体/主控端要操作被控端上的某个窗口，但不能打断被控端用户
// 正在使用的前台窗口，也不能挪动真实鼠标。
//
// 本模块验证三件事：
//   1. WGC `CreateForWindow` 只抓目标窗口的客户区+非客户区，不需要窗口在前台、不需要显示器级复制
//   2. `PostMessage`（键鼠消息）与 UIA（InvokePattern）可以在窗口不在前台时送达
//   3. 坐标换算以**客户区坐标**为准（ClientToScreen / ScreenToClient），不依赖虚拟桌面原点
//
// 所有步骤都会对比注入前后的 `GetForegroundWindow` 与 `GetCursorPos`，作为
// 「没有抬窗、没有移动指针」的证据。
//
// 用法（agent 构建）：
//   rebleach --bg-poc list                         列出可作为目标的顶层窗口
//   rebleach --bg-poc capture <目标> [out.png]     抓一帧 PNG（不激活窗口）
//   rebleach --bg-poc click   <目标> [x] [y]       客户区坐标点击（默认客户区中心）
//   rebleach --bg-poc key     <目标> <文本>         发送 WM_CHAR 文本
//   rebleach --bg-poc uia     <目标>               枚举 UIA 子元素并触发第一个可 Invoke 的元素
//   rebleach --bg-poc all     <目标>               依次执行 capture → click → key → uia
//
// `<目标>` 可以是 `0x` 十六进制窗口句柄，也可以是标题子串（不区分大小写）。
// release 构建是 GUI 子系统、没有控制台，报告同时写入 %ProgramData%\Rebleach\rebleach.log。
#![cfg(windows)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tracing::{info, warn};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationInvokePattern, TreeScope_Children,
    UIA_InvokePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowTextW,
    GetWindowThreadProcessId, IsWindow, IsWindowVisible, PostMessageW, WM_CHAR, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE,
};
use windows::core::{BOOL, Interface, factory};

/// 等 WGC 第一帧的最长时间：窗口最小化/被完全遮挡时 WGC 不出帧
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);

/// CLI 入口：`args` 是完整的 `std::env::args()`，返回进程退出码
pub fn run_cli(args: &[String]) -> i32 {
    ensure_dpi_aware();
    let Some(pos) = args.iter().position(|a| a == "--bg-poc") else {
        return 0;
    };
    let rest: Vec<&str> = args[pos + 1..].iter().map(|s| s.as_str()).collect();
    let r = match rest.first().copied().unwrap_or("list") {
        "list" => list_windows(),
        "capture" => resolve(rest.get(1)).and_then(|h| capture_cmd(h, rest.get(2).copied())),
        "click" => resolve(rest.get(1)).and_then(|h| click_cmd(h, rest.get(2), rest.get(3))),
        "key" => match (resolve(rest.get(1)), rest.get(2)) {
            (Ok(h), Some(text)) => key_cmd(h, text),
            (Err(e), _) => Err(e),
            (_, None) => Err(anyhow!("用法: --bg-poc key <目标> <文本>")),
        },
        "uia" => resolve(rest.get(1)).and_then(uia_cmd),
        "all" => resolve(rest.get(1)).and_then(|h| {
            capture_cmd(h, None)?;
            click_cmd(h, None, None)?;
            key_cmd(h, "a")?;
            uia_cmd(h)
        }),
        other => Err(anyhow!(
            "未知子命令 {other}（可选 list/capture/click/key/uia/all）"
        )),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            warn!("🪟 [bg-poc] 失败: {e:#}");
            eprintln!("[bg-poc] 失败: {e:#}");
            1
        }
    }
}

// ============================================================
// 目标窗口解析 / 枚举
// ============================================================

/// 让进程进入 Per-Monitor V2 DPI 感知。
/// 否则 GetClientRect / ScreenToClient 返回的是被 DPI 虚拟化过的逻辑坐标，
/// 投递出去的客户区坐标会在 125%/150% 缩放下整体偏移（这是窗口级注入最常见的坑）。
fn ensure_dpi_aware() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // 已被清单或其它代码设置过会返回失败，忽略即可（只要已经是 PerMonitor 系列）
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

struct WindowBrief {
    hwnd: HWND,
    title: String,
    class: String,
    pid: u32,
    client_w: i32,
    client_h: i32,
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

unsafe fn window_brief(hwnd: HWND) -> WindowBrief {
    let mut cbuf = [0u16; 256];
    let cn = unsafe { GetClassNameW(hwnd, &mut cbuf) };
    let class = if cn > 0 {
        String::from_utf16_lossy(&cbuf[..cn as usize])
    } else {
        String::new()
    };
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut client) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    WindowBrief {
        hwnd,
        title: window_title(hwnd),
        class,
        pid,
        client_w: client.right - client.left,
        client_h: client.bottom - client.top,
    }
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<WindowBrief>) };
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        let b = unsafe { window_brief(hwnd) };
        // 只列有标题、客户区非空的顶层窗口：消息注入和抓帧对这类窗口才有意义
        if !b.title.is_empty() && b.client_w > 0 && b.client_h > 0 {
            out.push(b);
        }
    }
    BOOL(1)
}

fn enum_windows() -> Vec<WindowBrief> {
    let mut out: Vec<WindowBrief> = Vec::new();
    let _ = unsafe {
        EnumWindows(
            Some(enum_proc),
            LPARAM(&mut out as *mut Vec<WindowBrief> as isize),
        )
    };
    out
}

fn list_windows() -> Result<()> {
    let self_pid = std::process::id();
    let wins = enum_windows();
    info!("🪟 [bg-poc] 可见顶层窗口 {} 个：", wins.len());
    for w in &wins {
        info!(
            "🪟 [bg-poc]   0x{:X} 客户区 {}x{}  pid={}  class={}  title={}",
            w.hwnd.0 as usize, w.client_w, w.client_h, w.pid, w.class, w.title
        );
        if w.pid == self_pid {
            info!("🪟 [bg-poc]        （本进程窗口，不适合做目标）");
        }
    }
    Ok(())
}

/// 解析目标：`0x...` 当句柄，否则按标题子串匹配（取第一个）
fn resolve(arg: Option<&&str>) -> Result<HWND> {
    let Some(spec) = arg.copied() else {
        // 未指定：用当前前台窗口，仅对 capture 合理（click/key 建议显式指定）
        let fg = unsafe { GetForegroundWindow() };
        if fg.0.is_null() {
            bail!("没有前台窗口，请显式指定目标（--bg-poc list 查看候选）");
        }
        return Ok(fg);
    };
    if let Some(hex) = spec.strip_prefix("0x").or_else(|| spec.strip_prefix("0X")) {
        let v = usize::from_str_radix(hex, 16).with_context(|| format!("句柄格式错误: {spec}"))?;
        let hwnd = HWND(v as *mut core::ffi::c_void);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            bail!("0x{v:X} 不是有效窗口句柄");
        }
        return Ok(hwnd);
    }
    let needle = spec.to_ascii_lowercase();
    let wins = enum_windows();
    let hit = wins
        .iter()
        .find(|w| w.title.to_ascii_lowercase().contains(&needle))
        .ok_or_else(|| anyhow!("没有标题包含 \"{spec}\" 的可见窗口（--bg-poc list 查看候选）"))?;
    info!(
        "🪟 [bg-poc] 目标: 0x{:X} title={}",
        hit.hwnd.0 as usize, hit.title
    );
    Ok(hit.hwnd)
}

// ============================================================
// 注入前后 UI 状态快照：证明不抬窗、不移动指针
// ============================================================
struct UiSnapshot {
    foreground: HWND,
    cursor: POINT,
}

fn snapshot_ui() -> UiSnapshot {
    let mut p = POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    UiSnapshot {
        foreground: unsafe { GetForegroundWindow() },
        cursor: p,
    }
}

fn describe_foreground(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return "0x0(无)".to_string();
    }
    let title = window_title(hwnd);
    format!("0x{:X}({title})", hwnd.0 as usize)
}

/// 打印前后对比并给出结论；返回是否「完全没扰动」
fn report_untouched(tag: &str, before: &UiSnapshot, after: &UiSnapshot) -> bool {
    let fg_same = before.foreground == after.foreground;
    let cur_same = before.cursor.x == after.cursor.x && before.cursor.y == after.cursor.y;
    info!(
        "🪟 [bg-poc] {} 前台窗口: {} → {}（{}）",
        tag,
        describe_foreground(before.foreground),
        describe_foreground(after.foreground),
        if fg_same { "未变" } else { "已变！" }
    );
    info!(
        "🪟 [bg-poc] {} 鼠标位置: ({},{}) → ({},{})（{}）",
        tag,
        before.cursor.x,
        before.cursor.y,
        after.cursor.x,
        after.cursor.y,
        if cur_same { "未变" } else { "已变！" }
    );
    fg_same && cur_same
}

// ============================================================
// 1) WGC CreateForWindow：窗口级抓帧（不激活窗口）
// ============================================================
fn capture_cmd(hwnd: HWND, out: Option<&str>) -> Result<()> {
    let client = client_rect(hwnd)?;
    info!(
        "🪟 [bg-poc] 目标窗口 0x{:X} title={} 客户区 {}x{} dpi={}",
        hwnd.0 as usize,
        window_title(hwnd),
        client.right - client.left,
        client.bottom - client.top,
        unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) }
    );
    let before = snapshot_ui();
    let t0 = Instant::now();
    let (w, h, bgra) = grab_window_bgra(hwnd)?;
    let elapsed = t0.elapsed();
    let after = snapshot_ui();
    info!(
        "🪟 [bg-poc] WGC CreateForWindow 抓帧成功: {w}x{h}，耗时 {:.0}ms",
        elapsed.as_secs_f64() * 1000.0
    );
    report_untouched("抓帧", &before, &after);

    let path = out
        .map(PathBuf::from)
        .unwrap_or_else(|| default_png_path(hwnd));
    save_png(&path, w, h, &bgra)?;
    info!("🪟 [bg-poc] 已保存 PNG: {}", path.display());
    Ok(())
}

fn default_png_path(hwnd: HWND) -> PathBuf {
    let dir = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Rebleach");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("bg-poc-{:X}.png", hwnd.0 as usize))
}

fn grab_window_bgra(hwnd: HWND) -> Result<(u32, u32, Vec<u8>)> {
    let device = create_device()?;
    let context = unsafe { device.GetImmediateContext() }.context("取 D3D11 上下文失败")?;
    let dxgi: IDXGIDevice = device.cast().context("D3D11 设备转 DXGI 失败")?;
    let rt_device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
        .context("创建 WinRT D3D11 设备失败")?
        .cast()
        .context("转换为 IDirect3DDevice 失败")?;
    let interop: IGraphicsCaptureItemInterop =
        factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("取 GraphicsCaptureItem 工厂失败")?;
    // 关键点 1：CreateForWindow 而不是 CreateForMonitor —— 只采这一个窗口，
    // 不依赖该窗口在前台，也不需要显示器级桌面复制
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
        .context("CreateForWindow 失败（窗口可能已销毁或属于更高权限进程）")?;
    let size = item.Size().context("取捕获项尺寸失败")?;

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &rt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .context("创建帧池失败")?;
    let session = pool
        .CreateCaptureSession(&item)
        .context("创建捕获会话失败")?;
    // 黄框/鼠标指针只是显示层装饰：都关掉，避免影响被控端用户
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(false);
    session.StartCapture().context("启动捕获失败")?;

    // 关键点 2：窗口不在前台也能出帧，但最小化/被完全遮挡时 WGC 不出帧 → 超时明确报错
    let frame = {
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        loop {
            match pool.TryGetNextFrame() {
                Ok(f) => break f,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    let _ = session.Close();
                    let _ = pool.Close();
                    return Err(anyhow!("{FIRST_FRAME_TIMEOUT:?} 内没有收到 WGC 帧: {e}"));
                }
            }
        }
    };

    let surface = frame.Surface().context("取帧表面失败")?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().context("帧表面转 DXGI 接口失败")?;
    let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.context("取帧纹理失败")?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    let (w, h) = (desc.Width, desc.Height);

    let staging = create_staging(&device, w, h)?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.CopyResource(&staging, &texture) };
    let map_res = unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) };
    if map_res.is_err() {
        let _ = frame.Close();
        let _ = session.Close();
        let _ = pool.Close();
        return Err(anyhow!("回读纹理 Map 失败: {map_res:?}"));
    }
    let row_bytes = (w * 4) as usize;
    let mut out = vec![0u8; row_bytes * h as usize];
    unsafe {
        let src = mapped.pData as *const u8;
        for row in 0..h as usize {
            std::ptr::copy_nonoverlapping(
                src.add(row * mapped.RowPitch as usize),
                out.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        context.Unmap(&staging, 0);
    }

    let _ = frame.Close();
    let _ = session.Close();
    let _ = pool.Close();
    Ok((w, h, out))
}

fn create_device() -> Result<ID3D11Device> {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .context("D3D11CreateDevice 失败")?;
    device.context("D3D11CreateDevice 未返回设备")
}

fn create_staging(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .context("CreateTexture2D（staging）失败")?;
    tex.context("CreateTexture2D 未返回纹理")
}

fn save_png(path: &PathBuf, w: u32, h: u32, bgra: &[u8]) -> Result<()> {
    let mut rgba = vec![0u8; bgra.len()];
    for (dst, px) in rgba.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
        dst[0] = px[2]; // R
        dst[1] = px[1]; // G
        dst[2] = px[0]; // B
        dst[3] = px[3]; // A
    }
    let img =
        image::RgbaImage::from_raw(w, h, rgba).ok_or_else(|| anyhow!("PNG 像素缓冲尺寸不匹配"))?;
    img.save(path)
        .with_context(|| format!("写 PNG 失败: {}", path.display()))?;
    Ok(())
}

// ============================================================
// 2) PostMessage 注入：键鼠消息 + 客户区坐标
// ============================================================
fn client_rect(hwnd: HWND) -> Result<RECT> {
    let mut r = RECT::default();
    unsafe { GetClientRect(hwnd, &mut r) }.context("GetClientRect 失败")?;
    Ok(r)
}

/// WM_MOUSE* 的 lParam：低 16 位 x、高 16 位 y，单位是**客户区坐标**
fn make_lparam(x: i32, y: i32) -> LPARAM {
    let packed = ((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF);
    LPARAM(packed as isize)
}

fn click_cmd(hwnd: HWND, x: Option<&&str>, y: Option<&&str>) -> Result<()> {
    let client = client_rect(hwnd)?;
    let (cw, ch) = (client.right - client.left, client.bottom - client.top);
    let cx = match x {
        Some(v) => v.parse::<i32>().context("x 坐标必须是整数")?,
        None => cw / 2,
    };
    let cy = match y {
        Some(v) => v.parse::<i32>().context("y 坐标必须是整数")?,
        None => ch / 2,
    };
    if cx < 0 || cy < 0 || cx >= cw || cy >= ch {
        bail!("客户区坐标 ({cx},{cy}) 超出范围（客户区 {cw}x{ch}）");
    }

    // 坐标换算验证：客户区坐标 ↔ 屏幕坐标，注入只用客户区坐标，
    // 与虚拟桌面原点/多显示器偏移无关
    let mut probe = POINT { x: cx, y: cy };
    let _ = unsafe { ClientToScreen(hwnd, &mut probe) };
    let mut back = POINT {
        x: probe.x,
        y: probe.y,
    };
    let _ = unsafe { ScreenToClient(hwnd, &mut back) };
    info!(
        "🪟 [bg-poc] 客户区 ({cx},{cy}) ↔ 屏幕 ({},{})（回算 ({},{}), 期望 ({cx},{cy})）",
        probe.x, probe.y, back.x, back.y
    );

    let before = snapshot_ui();
    let lp = make_lparam(cx, cy);
    // PostMessage 只进目标窗口的消息队列，不移动真实光标、不改变前台窗口
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), lp);
        std::thread::sleep(Duration::from_millis(30));
        let _ = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(1), lp); // MK_LBUTTON=1
        std::thread::sleep(Duration::from_millis(30));
        let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), lp);
    }
    std::thread::sleep(Duration::from_millis(60));
    let after = snapshot_ui();
    info!(
        "🪟 [bg-poc] 已向 0x{:X} 投递后台点击 ({cx},{cy})",
        hwnd.0 as usize
    );
    report_untouched("后台点击", &before, &after);
    Ok(())
}

fn key_cmd(hwnd: HWND, text: &str) -> Result<()> {
    let before = snapshot_ui();
    for ch in text.chars() {
        // WM_CHAR 走窗口消息队列：不需要窗口在前台，也不需要真实键盘焦点
        // （对比 SendInput：后者会强制切前台并占用物理输入队列）
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CHAR, WPARAM(ch as u32 as usize), LPARAM(1));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(60));
    let after = snapshot_ui();
    info!(
        "🪟 [bg-poc] 已向 0x{:X} 投递 {} 个 WM_CHAR",
        hwnd.0 as usize,
        text.chars().count()
    );
    report_untouched("后台文本注入", &before, &after);
    Ok(())
}

// ============================================================
// 3) UIA：枚举子元素并按 InvokePattern 触发（不激活窗口）
// ============================================================
fn control_type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50008 => "List",
        50011 => "MenuItem",
        50020 => "Text",
        50030 => "Document",
        50032 => "Window",
        50033 => "Pane",
        50034 => "ScrollBar",
        50036 => "TabItem",
        _ => "Other",
    }
}

fn uia_cmd(hwnd: HWND) -> Result<()> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoInitializeEx,
    };

    // UIA 走 COM，线程内初始化一次即可（重复初始化返回 S_FALSE，可忽略）
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let automation: IUIAutomation = unsafe {
        windows::Win32::System::Com::CoCreateInstance(
            &CUIAutomation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    }
    .context("创建 IUIAutomation 失败（UIA 服务可能被禁用）")?;
    let root = unsafe { automation.ElementFromHandle(hwnd) }
        .context("UIA ElementFromHandle 失败（目标进程可能以更高权限运行）")?;
    let cond = unsafe { automation.CreateTrueCondition() }.context("创建 UIA 条件失败")?;
    let children =
        unsafe { root.FindAll(TreeScope_Children, &cond) }.context("UIA FindAll 失败")?;
    let n = unsafe { children.Length() }.context("取 UIA 元素数量失败")?;
    info!("🪟 [bg-poc] UIA 直接子元素 {n} 个");

    let before = snapshot_ui();
    let mut invoked = false;
    for i in 0..n {
        let Ok(el) = (unsafe { children.GetElement(i) }) else {
            continue;
        };
        let name = unsafe { el.CurrentName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let ctype = unsafe { el.CurrentControlType() }
            .map(|t| t.0)
            .unwrap_or(-1);
        info!(
            "🪟 [bg-poc]   [{}] {} \"{}\"",
            i,
            control_type_name(ctype),
            name
        );
        if invoked {
            continue;
        }
        // 优先用 InvokePattern：它是「不激活窗口即可触发」的那类 pattern
        if let Ok(invoke) =
            unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
        {
            match unsafe { invoke.Invoke() } {
                Ok(()) => {
                    info!(
                        "🪟 [bg-poc] 已通过 UIA InvokePattern 触发 [{}] \"{}\"",
                        i, name
                    );
                    invoked = true;
                }
                Err(e) => warn!("🪟 [bg-poc] UIA Invoke 失败 [{}]: {e}", i),
            }
        }
    }
    if !invoked {
        info!("🪟 [bg-poc] 没有找到支持 InvokePattern 的子元素（仅枚举，未注入）");
    }
    std::thread::sleep(Duration::from_millis(120));
    let after = snapshot_ui();
    report_untouched("UIA 触发", &before, &after);
    Ok(())
}
