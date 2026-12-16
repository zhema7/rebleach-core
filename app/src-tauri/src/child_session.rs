// L2 Child Session PoC：验证 Windows「子会话」能否作为被控端的独立桌面
//
// 背景（对应评估报告 L2 路径）：
//   Windows 10/11 内部有一套「child session」（子会话）机制：在同一登录会话下再派生
//   一个隔离的会话（Windows Sandbox / Defender Application Guard / MDAG 用它跑容器）。
//   如果它能被普通远控进程创建和进入，就等于拿到了「用户看不见的第二块桌面」，
//   截屏与注入都不再影响被控端当前前台。
//
// 相关入口都来自 wtsapi32.dll，但只有前两个在公开 SDK 里：
//   WTSEnableChildSessions(BOOL)     开/关子会话支持（Win8+，SDK 有声明）
//   WTSIsChildSessionsEnabled(BOOL*) 查询当前是否已开启
//   WTSGetChildSessionId(DWORD*)     取「当前会话的子会话」ID
//   ConnectToChildSession            不在公开 SDK / 导入库中（本 PoC 只探测导出是否存在）
//
// 本模块全部用 `LoadLibraryW` + `GetProcAddress` 动态解析：子会话 API 在部分
// SKU（尤其家庭版）上可能缺失，静态导入会在加载期就失败。
// 所有步骤都会打印返回码，并保证结束时把 WTSEnableChildSessions 恢复原状（可回滚）。
//
// 用法：rebleach --child-session-poc
#![cfg(windows)]

use std::ffi::c_void;

use anyhow::{Context, Result, anyhow};
use tracing::{info, warn};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::core::{BOOL, PCSTR, s, w};

/// WTSEnableChildSessions(BOOL) -> BOOL
type FnEnableChildSessions = unsafe extern "system" fn(BOOL) -> BOOL;
/// WTSIsChildSessionsEnabled(BOOL*) -> BOOL
type FnIsChildSessionsEnabled = unsafe extern "system" fn(*mut BOOL) -> BOOL;
/// WTSGetChildSessionId(u32*) -> BOOL
type FnGetChildSessionId = unsafe extern "system" fn(*mut u32) -> BOOL;

/// wtsapi32.dll 句柄 + 动态解析出来的入口（缺失的为 None）
struct WtsApi {
    lib: HMODULE,
    enable: Option<FnEnableChildSessions>,
    is_enabled: Option<FnIsChildSessionsEnabled>,
    get_child: Option<FnGetChildSessionId>,
    connect: Option<*const c_void>,
}

impl WtsApi {
    fn load() -> Result<Self> {
        let lib = unsafe { LoadLibraryW(w!("wtsapi32.dll")) }
            .context("加载 wtsapi32.dll 失败（正常 Windows 都应该存在）")?;

        unsafe fn resolve<T>(lib: HMODULE, name: PCSTR) -> Option<T> {
            let p = unsafe { GetProcAddress(lib, name) };
            p.map(|f| unsafe { std::mem::transmute_copy::<_, T>(&f) })
        }

        let enable = unsafe { resolve::<FnEnableChildSessions>(lib, s!("WTSEnableChildSessions")) };
        let is_enabled =
            unsafe { resolve::<FnIsChildSessionsEnabled>(lib, s!("WTSIsChildSessionsEnabled")) };
        let get_child = unsafe { resolve::<FnGetChildSessionId>(lib, s!("WTSGetChildSessionId")) };
        // 公开 SDK 没有这个入口，存在与否本身就是本 PoC 要记录的结论
        let connect =
            unsafe { GetProcAddress(lib, s!("ConnectToChildSession")) }.map(|f| f as *const c_void);

        Ok(Self {
            lib,
            enable,
            is_enabled,
            get_child,
            connect,
        })
    }
}

impl Drop for WtsApi {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.lib) };
    }
}

/// 记录一次 API 调用的布尔结果与 GetLastError
fn report_bool(tag: &str, ok: BOOL) -> bool {
    let err = unsafe { windows::Win32::Foundation::GetLastError() };
    if ok.as_bool() {
        info!("🧪 [child-session] {tag}: 成功");
        true
    } else {
        warn!(
            "🧪 [child-session] {tag}: 失败（GetLastError={} / 0x{:X}）",
            err.0, err.0
        );
        false
    }
}

/// 当前系统版本/SKU：家庭版预期不支持子会话，必须记录实际行为
fn os_info() -> String {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok(key) = hklm.open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion") else {
        return "读取注册表 CurrentVersion 失败".to_string();
    };
    let get = |name: &str| {
        key.get_value::<String, _>(name)
            .unwrap_or_else(|_| "?".to_string())
    };
    format!(
        "{} / {} / build {} / UBR {} / DisplayVersion {}",
        get("ProductName"),
        get("EditionID"),
        get("CurrentBuildNumber"),
        get("UBR"),
        get("DisplayVersion")
    )
}

pub fn run_cli() -> i32 {
    match run() {
        Ok(()) => 0,
        Err(e) => {
            warn!("🧪 [child-session] PoC 失败: {e:#}");
            eprintln!("[child-session] 失败: {e:#}");
            1
        }
    }
}

fn run() -> Result<()> {
    info!("🧪 [child-session] ==== L2 Child Session PoC 开始 ====");
    info!("🧪 [child-session] 系统: {}", os_info());
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    info!("🧪 [child-session] 当前活动控制台会话 ID: {console}");

    let api = WtsApi::load()?;
    info!(
        "🧪 [child-session] 导出探测: WTSEnableChildSessions={} WTSIsChildSessionsEnabled={} \
         WTSGetChildSessionId={} ConnectToChildSession={}",
        api.enable.is_some(),
        api.is_enabled.is_some(),
        api.get_child.is_some(),
        api.connect.is_some()
    );

    if api.enable.is_none() || api.get_child.is_none() {
        warn!(
            "🧪 [child-session] 本机 wtsapi32 缺少子会话入口：该 SKU（很可能家庭版/精简版）\
             不支持此机制，L2 路径不可用。结论：按 L1（窗口级）或虚拟屏方案落地。"
        );
        return Ok(());
    }

    // —— 1) 记录开启前的状态，结束时按原样恢复 ——
    let was_enabled = match api.is_enabled {
        Some(f) => {
            let mut flag = BOOL(0);
            if report_bool("WTSIsChildSessionsEnabled(开启前)", unsafe {
                f(&mut flag)
            }) {
                flag.as_bool()
            } else {
                false
            }
        }
        None => false,
    };
    info!("🧪 [child-session] 开启前子会话状态: {was_enabled}");

    // —— 2) 开启子会话支持 ——
    let enable = api.enable.context("WTSEnableChildSessions 未解析")?;
    let enabled_ok = report_bool("WTSEnableChildSessions(TRUE)", unsafe { enable(BOOL(1)) });
    if !enabled_ok {
        // 回滚：即使开启失败也把状态显式写回 FALSE，避免留下半开状态
        let _ = unsafe { enable(BOOL(0)) };
        warn!(
            "🧪 [child-session] WTSEnableChildSessions 被拒绝：普通用户/无 SeTcbPrivilege 时\
             预期如此，需要以 SYSTEM 服务身份（rebleach --service）重跑本 PoC。"
        );
    }

    // —— 3) 查询开启后的状态 ——
    if let Some(f) = api.is_enabled {
        let mut flag = BOOL(0);
        if report_bool("WTSIsChildSessionsEnabled(开启后)", unsafe {
            f(&mut flag)
        }) {
            info!("🧪 [child-session] 开启后子会话状态: {}", flag.as_bool());
        }
    }

    // —— 4) 取子会话 ID ——
    let get_child = api.get_child.context("WTSGetChildSessionId 未解析")?;
    let mut child_id = u32::MAX;
    if report_bool("WTSGetChildSessionId", unsafe { get_child(&mut child_id) }) {
        info!("🧪 [child-session] 子会话 ID = {child_id}");
        if child_id == u32::MAX || child_id == 0 {
            warn!(
                "🧪 [child-session] 子会话 ID 无效（{child_id}）：说明「没有已存在的子会话」。\
                 该 API 只返回**已创建**的子会话，不会替你创建；实际创建需要\
                 CreateProcessAsUser 到子会话令牌，属下一步工作。"
            );
        } else {
            // 子会话存在：验证能否拿到该会话的用户令牌（进入该桌面的前提）
            let mut token = HANDLE::default();
            let q = unsafe { WTSQueryUserToken(child_id, &mut token) };
            match q {
                Ok(()) => {
                    info!(
                        "🧪 [child-session] WTSQueryUserToken({child_id}) 成功，可派生进程进入该会话"
                    );
                    let _ = unsafe { CloseHandle(token) };
                }
                Err(e) => warn!(
                    "🧪 [child-session] WTSQueryUserToken({child_id}) 失败: {e}\
                     （需要 SeTcbPrivilege，仅 SYSTEM 服务可调）"
                ),
            }
        }
    }

    // —— 5) ConnectToChildSession 探测结论 ——
    match api.connect {
        Some(_) => warn!(
            "🧪 [child-session] 发现未公开导出 ConnectToChildSession：签名未公开，本 PoC 不直接调用。\
             后续需要逆向后确认参数（预计与 WTSConnectSession 类似），再决定是否纳入。"
        ),
        None => info!(
            "🧪 [child-session] 未发现 ConnectToChildSession 导出（与公开 SDK 一致）：\
             进入子会话只能走「子会话令牌 + CreateProcessAsUser/SetThreadDesktop」路径。"
        ),
    }

    // —— 6) 回滚：恢复到开启前状态 ——
    if !was_enabled {
        let ok = report_bool("WTSEnableChildSessions(FALSE) 恢复", unsafe {
            enable(BOOL(0))
        });
        if !ok {
            warn!("🧪 [child-session] 恢复失败：重启后子会话开关会回到默认值，不影响系统稳定");
        }
    } else {
        info!("🧪 [child-session] 开启前本就是开启状态，保持不动");
    }

    info!("🧪 [child-session] ==== L2 Child Session PoC 结束 ====");
    if !enabled_ok {
        return Err(anyhow!(
            "WTSEnableChildSessions 失败：本机当前权限/SKU 不支持子会话，详见上方日志"
        ));
    }
    Ok(())
}
