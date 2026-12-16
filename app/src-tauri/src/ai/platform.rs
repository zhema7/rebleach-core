//! 平台适配入口：把 L1/L2 执行面与持久化授权接到桥接层。
//!
//! 非 Windows：不注入任何执行面，`TargetRouter` 对 Window/Seat 目标明确失败，
//! 默认构建（Linux/macOS CI）保持可用；Windows：注入 WGC 窗口执行面与
//! Child Session Seat。

use std::sync::Arc;

use super::grant::{FileGrantStore, GrantStore, InMemoryGrantStore};
use super::target::TargetRouter;

/// 默认目标路由。Windows 上接线 L1/L2；其他平台为空路由（明确失败，不静默回退）。
pub fn default_router() -> TargetRouter {
    #[cfg(windows)]
    {
        crate::ai::windows_l2::router()
    }
    #[cfg(not(windows))]
    {
        TargetRouter::new(None)
    }
}

/// 授权存储：优先文件落盘，失败时退回内存，避免阻塞启动。
pub fn default_grant_store() -> Arc<dyn GrantStore> {
    match FileGrantStore::open_default() {
        Ok(store) => {
            store.purge_expired(now_ms());
            Arc::new(store)
        }
        Err(_) => Arc::new(InMemoryGrantStore::new()),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use crate::ai::target::ExecutionTarget;

    #[test]
    fn non_windows_router_rejects_all_remote_planes() {
        let router = default_router();
        assert!(router.seat().is_none());
        assert!(!router.window_wired());
        assert!(
            router
                .session_for(&ExecutionTarget::Seat(crate::ai::target::SeatTarget {
                    id: "seat-a".into()
                }))
                .is_err()
        );
        assert!(
            router
                .session_for(&ExecutionTarget::Window(crate::ai::target::WindowTarget {
                    hwnd: 1,
                    pid: None,
                    title: None
                }))
                .is_err()
        );
        assert!(router.session_for(&ExecutionTarget::Foreground).unwrap().is_none());
    }
}
