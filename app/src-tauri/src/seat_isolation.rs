// Phase 0 · 座位隔离（seat isolation）可证伪 PoC
//
// 目的：一次性、可复现地回答一个问题——
//   「虚拟屏 + 独立 desktop / 子会话」这条路线，能不能在**不抢用户前台焦点**的前提下
//   稳定注入输入？如果能，走哪条注入路径（SendInput / PostMessage / UIA）？
//
// 本 PoC 不追求功能完整，只追求**可证伪**：每个结论都写成一条 STEP 记录，
// 带 PASS/FAIL/UNKNOWN 与现场证据（GetForegroundWindow、GetCursorPos、消息计数器、
// 控件文本回读），跑完在末尾打印 CLAIM 汇总，任何一条不成立都能被复现推翻。
//
// 测的三条路径（同一次运行内对比）：
//   P1  CreateDesktop + SetThreadDesktop + SendInput
//   P2  PostMessage(WM_LBUTTONDOWN/WM_CHAR) 到目标窗口/控件
//   P3  UIA(ValuePattern.SetValue) 到目标控件
//
// 依次进行的场景：
//   S1 记录环境（OS/SKU/完整性/会话/RDP/显示器数/当前桌面/输入桌面）
//   S2 新建私有 desktop，在其上创建本 PoC 的测试窗口（消息计数器）
//   S3 在该 desktop 上以独立进程启动 notepad（STARTUPINFO.lpDesktop）
//   S4 P2：向测试窗口与 notepad 编辑框投递点击/文本，验证是否收到
//   S5 P1：在该 desktop 的线程里 SendInput，记录返回值与是否到达
//   S6 P3：UIA 跨桌面操作 notepad 编辑框
//   S7（可选，默认关闭）SwitchDesktop 对照实验：证明 P1 要成立必须切走用户桌面
//   S8 清理：结束 notepad、退出消息循环、关闭 desktop 句柄
//
// 用法（agent 构建）：
//   rebleach.exe --seat-isolation-poc
//   rebleach.exe --seat-isolation-poc --unsafe-switch-desktop   # 会真实切换控制台桌面
//
// 说明：
// - release 构建是 GUI 子系统、没有控制台，结果同时写 %ProgramData%\Rebleach\rebleach.log；
// - 默认**不会**向用户当前桌面注入任何输入，只有 --unsafe-switch-desktop 才会短暂切换桌面；
// - 该 PoC 只依赖 user32/kernel32/advapi32 + UIAutomationCore，不引入新依赖。
#![cfg(windows)]

use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tracing::{info, warn};
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP,
    EnumDesktopWindows, GetThreadDesktop, GetUserObjectInformationW, OpenDesktopW,
    OpenInputDesktop, SetThreadDesktop, SwitchDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CreateProcessW, GetCurrentProcess, GetCurrentThreadId, OpenProcessToken,
    PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_ValuePatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowExW, GetClientRect, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowTextW, GetWindowThreadProcessId,
    MSG, PostMessageW, PostThreadMessageW, RegisterClassW, SM_CMONITORS, SM_REMOTESESSION,
    SMTO_ABORTIFHUNG, SW_SHOWNOACTIVATE, SendMessageTimeoutW, ShowWindow, TranslateMessage,
    WM_CHAR, WM_GETTEXT, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_QUIT, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::{BSTR, BOOL, PCWSTR, PWSTR, w};

/// 私有桌面名（会话内唯一；重复运行会复用同名桌面，属预期）
const DESKTOP_NAME: &str = "RebleachSeatPoc";
/// 测试窗口类名
const TEST_CLASS: &str = "RebleachSeatPocWnd";
/// 判定强度：UNKNOWN 表示环境不满足、本次无法验证（不是失败）
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail,
    Unknown,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Unknown => "UNKNOWN",
        }
    }
}

/// 消息计数器：由隔离桌面线程的 WndProc 累加，主线程只读
static TEST_CLICKS: AtomicU32 = AtomicU32::new(0);
static TEST_CHARS: AtomicU32 = AtomicU32::new(0);
static TEST_MOVES: AtomicI32 = AtomicI32::new(-1);

fn main_atom_reset() {
    TEST_CLICKS.store(0, Ordering::SeqCst);
    TEST_CHARS.store(0, Ordering::SeqCst);
    TEST_MOVES.store(-1, Ordering::SeqCst);
}

fn snapshot() -> (HWND, POINT) {
    let mut p = POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    (unsafe { GetForegroundWindow() }, p)
}

fn hwnd_str(h: HWND) -> String {
    if h.0.is_null() {
        "0x0".to_string()
    } else {
        format!("0x{:X}", h.0 as usize)
    }
}

/// 打一条机器可读的 STEP 记录：人看中文，脚本看 KEY=VALUE
fn step(id: &str, v: Verdict, detail: impl AsRef<str>) {
    let d = detail.as_ref();
    info!("🧷 [seat] STEP={id} RESULT={} {d}", v.as_str());
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

// ============================================================
// 测试窗口：注册一个最小窗口类，只统计收到的消息
// ============================================================
unsafe extern "system" fn test_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            TEST_CLICKS.fetch_add(1, Ordering::SeqCst);
        }
        WM_MOUSEMOVE => {
            // lparam 低 16 位 x、高 16 位 y（客户区坐标），只记录最后一次
            TEST_MOVES.store(lparam.0 as i32, Ordering::SeqCst);
        }
        WM_CHAR => {
            TEST_CHARS.fetch_add(1, Ordering::SeqCst);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 隔离桌面线程回报的信息
struct SeatInfo {
    thread_id: u32,
    /// HWND 是裸指针，不实现 Send；跨线程传输用 usize 承载，接收端再还原
    hwnd_raw: usize,
    /// 在本线程（桌面非输入桌面）上调用 SendInput 的返回值与 GetLastError
    sendinput_ret: u32,
    sendinput_err: u32,
}

impl SeatInfo {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd_raw as *mut core::ffi::c_void)
    }
}

// ============================================================
// 环境记录
// ============================================================
fn os_info() -> String {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok(key) = hklm.open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion") else {
        return "读取注册表失败".to_string();
    };
    let get = |n: &str| {
        key.get_value::<String, _>(n)
            .unwrap_or_else(|_| "?".to_string())
    };
    format!(
        "{} EditionID={} build={}.{} UBR={} DisplayVersion={}",
        get("ProductName"),
        get("EditionID"),
        get("CurrentBuildNumber"),
        get("CurrentMajorVersionNumber"),
        get("UBR"),
        get("DisplayVersion")
    )
}

/// 当前进程是否提权（管理员）
fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

/// 取句柄对应的桌面/窗口站名字
fn user_object_name(handle: HANDLE) -> String {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_err() {
        return format!("<读取失败 err={}>", unsafe { GetLastError() }.0);
    }
    let s = String::from_utf16_lossy(&buf);
    s.trim_end_matches('\0').to_string()
}

fn current_thread_desktop_name() -> String {
    unsafe {
        match GetThreadDesktop(GetCurrentThreadId()) {
            Ok(h) => user_object_name(HANDLE(h.0)),
            Err(e) => format!("<GetThreadDesktop 失败: {e}>"),
        }
    }
}

fn input_desktop_name() -> String {
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(h) => {
                let n = user_object_name(HANDLE(h.0));
                let _ = CloseDesktop(h);
                n
            }
            Err(e) => format!("<OpenInputDesktop 失败: {e}>"),
        }
    }
}

// ============================================================
// 启动隔离桌面线程
// ============================================================
fn start_seat_thread(desktop_name: &str) -> Result<(mpsc::Receiver<Result<SeatInfo>>, Arc<Vec<u16>>)> {
    let (tx, rx) = mpsc::channel::<Result<SeatInfo>>();

    // CreateDesktopW 的 lpDesktop 名字需要一个保持存活到线程结束的宽字符串
    let name_w = Arc::new(wide(desktop_name));
    let name_for_thread = name_w.clone();

    std::thread::spawn(move || {
        // 关键：先切到私有桌面，再在该线程创建任何窗口
        // （SetThreadDesktop 在已经创建过窗口/hook 的线程上会失败，所以必须新线程）
        let hdesk = match unsafe {
            CreateDesktopW(
                PCWSTR(name_for_thread.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x000F_01FF, // DESKTOP_ALL_ACCESS
                None,
            )
        } {
            Ok(h) => h,
            Err(e) => {
                let _ = tx.send(Err(anyhow!("CreateDesktopW 失败: {e}")));
                return;
            }
        };
        if let Err(e) = unsafe { SetThreadDesktop(hdesk) } {
            let _ = tx.send(Err(anyhow!("SetThreadDesktop 失败: {e}")));
            let _ = unsafe { CloseDesktop(hdesk) };
            return;
        }

        let thread_id = unsafe { GetCurrentThreadId() };
        let instance = match unsafe { GetModuleHandleW(None) } {
            Ok(h) => h,
            Err(e) => {
                let _ = tx.send(Err(anyhow!("GetModuleHandleW 失败: {e}")));
                return;
            }
        };

        let cls = wide(TEST_CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(test_wndproc),
            hInstance: instance.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        // 同名类在重复运行时已注册过，返回 0 属正常
        unsafe { RegisterClassW(&wc) };

        let title = wide("Rebleach Seat Isolation Test Window");
        let hwnd = match unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(cls.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                Some(instance.into()),
                None,
            )
        } {
            Ok(h) => h,
            Err(e) => {
                let _ = tx.send(Err(anyhow!("CreateWindowExW 失败: {e}")));
                return;
            }
        };
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };

        // P1 实验：在「非输入桌面」的线程上调用 SendInput，记录返回值与错误码。
        // 不移动真实光标 —— 这正是要证明的失败点。
        let mut input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 10,
                    dy: 10,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTDOWN,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let ret = unsafe { SendInput(std::slice::from_mut(&mut input), std::mem::size_of::<INPUT>() as i32) };
        let err = unsafe { GetLastError() }.0;

        if tx.send(Ok(SeatInfo {
            thread_id,
            hwnd_raw: hwnd.0 as usize,
            sendinput_ret: ret,
            sendinput_err: err,
        }))
        .is_err()
        {
            return;
        }

        // 消息循环：让窗口能接收 PostMessage（这是 P2 成立的前提）
        let mut msg = MSG::default();
        loop {
            let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if r.0 <= 0 {
                break;
            }
            let _ = unsafe { TranslateMessage(&msg) };
            unsafe { DispatchMessageW(&msg) };
        }

        let _ = unsafe { CloseDesktop(hdesk) };
    });

    Ok((rx, name_w))
}

// ============================================================
// 在隔离桌面上启动 notepad（STARTUPINFO.lpDesktop）
// ============================================================
struct Notepad {
    pi: PROCESS_INFORMATION,
}

impl Drop for Notepad {
    fn drop(&mut self) {
        unsafe {
            let _ = TerminateProcess(self.pi.hProcess, 0);
            let _ = CloseHandle(self.pi.hProcess);
            let _ = CloseHandle(self.pi.hThread);
        }
    }
}

fn spawn_notepad_on_desktop(desktop: &str) -> Result<Notepad> {
    let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let exe = format!(r"{sysroot}\System32\notepad.exe");
    let exe_w = wide(&exe);
    let mut cmd_w = wide(&format!("\"{exe}\""));
    // 桌面串必须是 winsta0\<desktop>
    let desk = format!("winsta0\\{desktop}");
    let mut desk_w = wide(&desk);

    let mut si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desk_w.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    unsafe {
        CreateProcessW(
            PCWSTR(exe_w.as_ptr()),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NEW_CONSOLE,
            None,
            PCWSTR::null(),
            &mut si,
            &mut pi,
        )
    }
    .with_context(|| format!("在桌面 {desk} 上启动 notepad 失败"))?;

    Ok(Notepad { pi })
}

/// 在指定桌面上按进程 ID 找顶层窗口
fn find_window_on_desktop(desktop: &str, pid: u32) -> Result<HWND> {
    let desk = format!("winsta0\\{desktop}");
    let desk_w = wide(&desk);
    let hdesk = unsafe {
        windows::Win32::System::StationsAndDesktops::OpenDesktopW(
            PCWSTR(desk_w.as_ptr()),
            DESKTOP_CONTROL_FLAGS(0),
            false,
            0x0001_0041, // DESKTOP_ENUMERATE | DESKTOP_READOBJECTS
        )
    }
    .with_context(|| format!("OpenDesktopW({desk}) 失败"))?;

    struct Ctx {
        pid: u32,
        found: Option<HWND>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        let mut wpid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut wpid)) };
        if wpid == ctx.pid {
            let mut rc = windows::Win32::Foundation::RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() && rc.right > 0 {
                ctx.found = Some(hwnd);
                return BOOL(0); // 找到即停
            }
        }
        BOOL(1)
    }

    let mut ctx = Ctx { pid, found: None };
    let _ = unsafe {
        EnumDesktopWindows(
            Some(hdesk),
            Some(cb),
            LPARAM(&mut ctx as *mut Ctx as isize),
        )
    };
    let _ = unsafe { CloseDesktop(hdesk) };
    ctx.found.ok_or_else(|| anyhow!("桌面上没有 pid={pid} 的可见窗口"))
}

/// 轮询等窗口出现（Notepad 启动到建窗有延迟）
fn wait_window(desktop: &str, pid: u32, timeout: Duration) -> Result<HWND> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(h) = find_window_on_desktop(desktop, pid) {
            return Ok(h);
        }
        if std::time::Instant::now() >= deadline {
            return Err(anyhow!("{timeout:?} 内没等到 pid={pid} 的窗口"));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

// ============================================================
// 注入实现
// ============================================================
fn post_click(hwnd: HWND, x: i32, y: i32) -> bool {
    let lp = (((y as u32) & 0xFFFF) << 16 | ((x as u32) & 0xFFFF)) as isize;
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), LPARAM(lp));
        std::thread::sleep(Duration::from_millis(20));
        let ok1 = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(1), LPARAM(lp)).is_ok();
        std::thread::sleep(Duration::from_millis(20));
        let ok2 = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), LPARAM(lp)).is_ok();
        ok1 && ok2
    }
}

fn post_text(hwnd: HWND, text: &str) -> usize {
    let mut sent = 0usize;
    for ch in text.chars() {
        if unsafe { PostMessageW(Some(hwnd), WM_CHAR, WPARAM(ch as u32 as usize), LPARAM(1)) }.is_ok()
        {
            sent += 1;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    sent
}

/// 跨进程读控件文本（超时防挂：目标可能在别的桌面且繁忙）
fn read_control_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let mut result = 0usize;
    let r = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            WPARAM(buf.len()),
            LPARAM(buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            1000,
            Some(&mut result),
        )
    };
    if r.0 == 0 && result == 0 {
        return String::new();
    }
    let n = result.min(buf.len() - 1);
    String::from_utf16_lossy(&buf[..n])
}

/// UIA 写值：返回 Ok(()) 表示 SetValue 调用成功（不代表值一定落进去）
fn uia_set_value(hwnd: HWND, value: &str) -> Result<()> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let automation: IUIAutomation = unsafe {
        CoCreateInstance(
            &CUIAutomation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    }
    .context("创建 IUIAutomation 失败")?;
    let el = unsafe { automation.ElementFromHandle(hwnd) }
        .context("ElementFromHandle 失败（跨桌面/跨权限常见）")?;
    let vp = unsafe { el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
        .context("目标不支持 ValuePattern")?;
    let b = BSTR::from(value);
    unsafe { vp.SetValue(&b) }.context("ValuePattern.SetValue 失败")?;
    Ok(())
}

// ============================================================
// 主流程
// ============================================================
pub fn run_cli(args: &[String]) -> i32 {
    let unsafe_switch = args.iter().any(|a| a == "--unsafe-switch-desktop");
    match run(unsafe_switch) {
        Ok(()) => 0,
        Err(e) => {
            warn!("🧷 [seat] PoC 未跑完: {e:#}");
            eprintln!("[seat-poc] 未跑完: {e:#}");
            2
        }
    }
}

fn run(unsafe_switch: bool) -> Result<()> {
    info!("🧷 [seat] ======== Phase 0 座位隔离 PoC 开始 ========");
    main_atom_reset();

    // ---------- S1 环境 ----------
    let (fg0, cur0) = snapshot();
    let mut sid = 0u32;
    let _ = unsafe { ProcessIdToSessionId(std::process::id(), &mut sid) };
    info!("🧷 [seat] OS: {}", os_info());
    info!(
        "🧷 [seat] 环境: elevated={} session_id={} rdp={} monitors={} 当前桌面={} 输入桌面={}",
        is_elevated(),
        sid,
        unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0,
        unsafe { GetSystemMetrics(SM_CMONITORS) },
        current_thread_desktop_name(),
        input_desktop_name()
    );
    info!(
        "🧷 [seat] 基线: 前台={} 光标=({},{})",
        hwnd_str(fg0),
        cur0.x,
        cur0.y
    );
    step(
        "S1",
        Verdict::Pass,
        format!(
            "foreground={} cursor=({},{}) session={sid} elevated={}",
            hwnd_str(fg0),
            cur0.x,
            cur0.y,
            is_elevated()
        ),
    );

    // ---------- S2 私有桌面 + 测试窗口 ----------
    let (rx, _name_w) = start_seat_thread(DESKTOP_NAME)?;
    let seat = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            step("S2", Verdict::Fail, format!("desktop_thread_error={e:#}"));
            return Err(e);
        }
        Err(_) => {
            step("S2", Verdict::Fail, "desktop_thread_timeout=10s");
            return Err(anyhow!("隔离桌面线程 10s 内没有回报（CreateDesktop 可能被策略拦截）"));
        }
    };
    info!(
        "🧷 [seat] 私有桌面已就绪: name={} tid={} test_hwnd={}",
        DESKTOP_NAME,
        seat.thread_id,
        hwnd_str(seat.hwnd())
    );
    step(
        "S2",
        Verdict::Pass,
        format!(
            "desktop={DESKTOP_NAME} tid={} hwnd={}",
            seat.thread_id,
            hwnd_str(seat.hwnd())
        ),
    );

    // ---------- S3 在私有桌面上启动 notepad ----------
    let notepad = match spawn_notepad_on_desktop(DESKTOP_NAME) {
        Ok(n) => {
            info!(
                "🧷 [seat] notepad 已启动: pid={}",
                n.pi.dwProcessId
            );
            step(
                "S3",
                Verdict::Pass,
                format!("notepad_pid={}", n.pi.dwProcessId),
            );
            Some(n)
        }
        Err(e) => {
            warn!("🧷 [seat] notepad 启动失败（后续 P2/P3 记为 UNKNOWN）: {e:#}");
            step("S3", Verdict::Fail, format!("notepad_error={e:#}"));
            None
        }
    };

    // ---------- S4 PostMessage 注入 ----------
    let (fg_before, cur_before) = snapshot();

    // 4a 测试窗口：可精确判定「消息是否到达」
    let click_ok = post_click(seat.hwnd(), 40, 40);
    std::thread::sleep(Duration::from_millis(120));
    let chars = post_text(seat.hwnd(), "seat");
    std::thread::sleep(Duration::from_millis(200));
    let clicks = TEST_CLICKS.load(Ordering::SeqCst);
    let got_chars = TEST_CHARS.load(Ordering::SeqCst);
    let moves = TEST_MOVES.load(Ordering::SeqCst);
    info!(
        "🧷 [seat] 测试窗口计数器: clicks={clicks} chars={got_chars} last_move_lparam={moves} \
         (post_click_ok={click_ok} sent_chars={chars})"
    );
    step(
        "S4a",
        if clicks >= 1 && got_chars >= 4 {
            Verdict::Pass
        } else {
            Verdict::Fail
        },
        format!("clicks={clicks} chars={got_chars} post_ok={click_ok} sent={chars}"),
    );

    // 4b notepad 编辑框：真实应用路径
    let mut edit_hwnd = None;
    if let Some(n) = notepad.as_ref() {
        match wait_window(DESKTOP_NAME, n.pi.dwProcessId, Duration::from_secs(8)) {
            Ok(top) => {
                let edit = unsafe {
                    FindWindowExW(Some(top), None, w!("Edit"), PCWSTR::null())
                };
                match edit {
                    Ok(edit) => {
                        edit_hwnd = Some(edit);
                        info!(
                            "🧷 [seat] notepad: top={} title={:?} edit={}",
                            hwnd_str(top),
                            window_title(top),
                            hwnd_str(edit)
                        );
                        let sent = post_text(edit, "seatpoc");
                        std::thread::sleep(Duration::from_millis(300));
                        let text = read_control_text(edit);
                        info!("🧷 [seat] notepad 文本回读: sent={sent} got={text:?}");
                        step(
                            "S4b",
                            if text.contains("seatpoc") {
                                Verdict::Pass
                            } else {
                                Verdict::Fail
                            },
                            format!("sent={sent} readback={text:?}"),
                        );
                    }
                    Err(e) => {
                        step("S4b", Verdict::Unknown, format!("find_edit_failed={e}"));
                    }
                }
            }
            Err(e) => step("S4b", Verdict::Unknown, format!("find_window_failed={e:#}")),
        }
    } else {
        step("S4b", Verdict::Unknown, "notepad_not_started");
    }

    // 注入前后焦点/光标对比（证明「没有抢前台、没有挪指针」）
    let (fg_after, cur_after) = snapshot();
    let fg_same = fg_after.0 == fg_before.0;
    let cur_same = cur_after.x == cur_before.x && cur_after.y == cur_before.y;
    info!(
        "🧷 [seat] 注入期间前台: {} → {}（{}）",
        hwnd_str(fg_before),
        hwnd_str(fg_after),
        if fg_same { "未变" } else { "已变" }
    );
    info!(
        "🧷 [seat] 注入期间光标: ({},{}) → ({},{})（{}）",
        cur_before.x,
        cur_before.y,
        cur_after.x,
        cur_after.y,
        if cur_same { "未变" } else { "已变" }
    );
    step(
        "S5a",
        if fg_same && cur_same {
            Verdict::Pass
        } else {
            Verdict::Fail
        },
        format!(
            "fg_same={fg_same} cursor_same={cur_same} fg={}",
            hwnd_str(fg_after)
        ),
    );

    // ---------- S5 SendInput（P1）----------
    info!(
        "🧷 [seat] 非输入桌面线程 SendInput: ret={} err={}（0 表示注入被系统拒绝）",
        seat.sendinput_ret, seat.sendinput_err
    );
    step(
        "S5b",
        if seat.sendinput_ret == 0 {
            Verdict::Pass // 「不可用」这一结论成立
        } else {
            Verdict::Fail // 居然成功 → 结论被推翻，需要重新评估
        },
        format!(
            "claim=sendinput_unavailable_on_private_desktop ret={} err={} test_clicks={}",
            seat.sendinput_ret,
            seat.sendinput_err,
            TEST_CLICKS.load(Ordering::SeqCst)
        ),
    );

    // ---------- S6 UIA（P3）----------
    match edit_hwnd {
        Some(edit) => match uia_set_value(edit, "seat-uia") {
            Ok(()) => {
                std::thread::sleep(Duration::from_millis(250));
                let v = read_control_text(edit);
                info!("🧷 [seat] UIA SetValue 后回读: {:?}", v);
                step(
                    "S6",
                    if v.contains("seat-uia") {
                        Verdict::Pass
                    } else {
                        Verdict::Fail
                    },
                    format!("readback={v:?}"),
                );
            }
            Err(e) => step("S6", Verdict::Fail, format!("uia_error={e:#}")),
        },
        None => step("S6", Verdict::Unknown, "no_edit_control"),
    }

    // ---------- S7（可选）SwitchDesktop 对照 ----------
    if unsafe_switch {
        info!("🧷 [seat] 警告：即将真实切换控制台桌面，屏幕会短暂切到空白桌面上");
        switch_desktop_experiment(seat.hwnd());
    } else {
        step(
            "S7",
            Verdict::Unknown,
            "skipped（如需对照实验请加 --unsafe-switch-desktop）",
        );
    }

    // ---------- S8 清理 ----------
    unsafe {
        let _ = PostThreadMessageW(seat.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
    }
    drop(notepad);
    std::thread::sleep(Duration::from_millis(300));
    info!(
        "🧷 [seat] 清理完成: test_clicks={} test_chars={}",
        TEST_CLICKS.load(Ordering::SeqCst),
        TEST_CHARS.load(Ordering::SeqCst)
    );

    // ---------- 汇总 ----------
    info!("🧷 [seat] ======== CLAIM 汇总 ========");
    info!("🧷 [seat] CLAIM-1 私有桌面可创建并可承载进程/窗口      见 S2/S3");
    info!("🧷 [seat] CLAIM-2 PostMessage 可跨桌面注入（不抢焦点）   见 S4a/S4b/S5a");
    info!("🧷 [seat] CLAIM-3 SendInput 在非输入桌面不可用           见 S5b");
    info!("🧷 [seat] CLAIM-4 UIA 可跨桌面写控件值                   见 S6");
    info!("🧷 [seat] ======== Phase 0 座位隔离 PoC 结束 ========");
    Ok(())
}

/// 对照实验：切到私有桌面 → 在「此时它已是输入桌面」的条件下 SendInput →
/// 再切回原桌面。用于证明 P1 的可行前提必然要打断用户当前桌面。
fn switch_desktop_experiment(test_hwnd: HWND) {
    let desk_w = wide(&format!("winsta0\\{DESKTOP_NAME}"));
    let target = unsafe {
        OpenDesktopW(
            PCWSTR(desk_w.as_ptr()),
            DESKTOP_CONTROL_FLAGS(0),
            false,
            0x0100_00FF, // SWITCHDESKTOP|READOBJECTS|ENUMERATE|CREATEWINDOW|...
        )
    };
    let Ok(target) = target else {
        step("S7", Verdict::Fail, "OpenDesktopW(target) 失败");
        return;
    };
    // 先保存当前输入桌面，保证一定能切回来
    let orig = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_SWITCHDESKTOP) };
    let before = TEST_CLICKS.load(Ordering::SeqCst);

    if unsafe { SwitchDesktop(target) }.is_err() {
        step("S7", Verdict::Fail, "SwitchDesktop(target) 失败");
        let _ = unsafe { CloseDesktop(target) };
        return;
    }
    std::thread::sleep(Duration::from_millis(400));

    let mut input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 10,
                dy: 10,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTDOWN | MOUSEEVENTF_LEFTUP,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let ret = unsafe {
        SendInput(
            std::slice::from_mut(&mut input),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    let err = unsafe { GetLastError() }.0;
    std::thread::sleep(Duration::from_millis(200));

    // 立刻切回，避免用户停留在空白桌面
    if let Ok(orig) = orig {
        let _ = unsafe { SwitchDesktop(orig) };
        let _ = unsafe { CloseDesktop(orig) };
    }
    let _ = unsafe { CloseDesktop(target) };

    std::thread::sleep(Duration::from_millis(200));
    let after = TEST_CLICKS.load(Ordering::SeqCst);
    info!(
        "🧷 [seat] 切桌面后 SendInput: ret={ret} err={err}，测试窗口点击计数 {before} → {after}"
    );
    step(
        "S7",
        if ret > 0 {
            Verdict::Pass
        } else {
            Verdict::Fail
        },
        format!(
            "claim=sendinput_requires_input_desktop ret={ret} err={err} clicks_before={before} clicks_after={after} hwnd={}",
            hwnd_str(test_hwnd)
        ),
    );
}
