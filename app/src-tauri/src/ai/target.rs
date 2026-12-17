//! 执行面抽象：前台、单个窗口、后台 Seat。
//!
//! 本模块只定义接口，不包含 Windows 实现。L1（窗口级后台）和 L2（子会话/隐藏桌面）
//! 分别实现 `SeatSession` 或后续的 `WindowSession`，由控制器按任务目标选择。
//! 默认目标保持 `Foreground`，因此现有 `rb_*` 工具行为不变。

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// 一次任务要操作的目标。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionTarget {
    /// 现有行为：被控端当前前台桌面。
    #[default]
    Foreground,
    /// L1：只操作指定窗口，不抬窗、不移动真实指针。
    Window(WindowTarget),
    /// L2：操作智能体专属后台会话/桌面。
    Seat(SeatTarget),
}

impl ExecutionTarget {
    pub fn label(&self) -> String {
        match self {
            Self::Foreground => "foreground".into(),
            Self::Window(w) => format!("window(hwnd={})", w.hwnd),
            Self::Seat(s) => format!("seat({})", s.id),
        }
    }

    pub fn is_foreground(&self) -> bool {
        matches!(self, Self::Foreground)
    }

    pub fn window(&self) -> Option<&WindowTarget> {
        match self {
            Self::Window(w) => Some(w),
            _ => None,
        }
    }

    pub fn seat(&self) -> Option<&SeatTarget> {
        match self {
            Self::Seat(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowTarget {
    /// 原生窗口句柄。跨进程传递时只作为不透明标识，不直接解引用。
    pub hwnd: u64,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatTarget {
    pub id: String,
}

/// Seat 的实现形态。Windows 侧对应窗口级（WGC）、隐藏桌面或 Child Session。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatKind {
    /// L1：只操作单个窗口，不抬窗、不移动真实指针。
    Window,
    HiddenDesktop,
    ChildSession,
    HeadlessSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatState {
    Unavailable,
    Starting,
    Ready,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatStatus {
    pub id: String,
    pub kind: SeatKind,
    pub state: SeatState,
    /// Windows 会话号；未创建时为 None。
    #[serde(default)]
    pub session_id: Option<u32>,
    /// 用户是否能看到这个 Seat。默认 false，但审计/UI 必须显式展示。
    pub user_visible: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatStartRequest {
    pub kind: SeatKind,
    /// 目标显示器索引；None 表示实现自行选择。
    #[serde(default)]
    pub monitor: Option<u32>,
    /// 是否允许用户看到 Seat；默认隐藏，但产品必须提供可见提示与接管入口。
    #[serde(default)]
    pub user_visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatObservation {
    pub capture_id: String,
    pub width: u32,
    pub height: u32,
    pub mime: String,
    /// 仅在该次观察需要把图像交给模型时填充；审计默认不落原图。
    #[serde(default)]
    pub image_base64: Option<String>,
    #[serde(default)]
    pub active_window: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SeatAction {
    Click {
        x: u32,
        y: u32,
        #[serde(default)]
        button: String,
    },
    Move {
        x: u32,
        y: u32,
    },
    Scroll {
        dy: i32,
    },
    Type {
        text: String,
    },
    Key {
        key: String,
    },
    Wait {
        ms: u64,
    },
    /// 在目标执行面内执行命令（L2 子会话内启动程序/查询；L1 窗口不支持）。
    Exec {
        command: String,
        #[serde(default = "default_exec_timeout")]
        timeout_secs: u64,
    },
}

fn default_exec_timeout() -> u64 {
    30
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatActionResult {
    pub ok: bool,
    pub detail: String,
}

/// L2/L1 执行面需要实现的最小接口。
///
/// 注意：该 trait 只描述能力，不代表已经接入协议。Windows 实现应在隔离 PoC 验证后
/// 再通过 `ControlMsg` 新能力接入，且必须两端同步协议副本。
#[async_trait]
pub trait SeatSession: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> SeatKind;
    fn status(&self) -> SeatStatus;

    async fn start(&self, request: SeatStartRequest) -> Result<SeatStatus, String>;
    async fn stop(&self) -> Result<(), String>;
    async fn observe(&self, max_width: u32) -> Result<SeatObservation, String>;
    async fn act(&self, action: SeatAction) -> Result<SeatActionResult, String>;
}

/// 未接线时的占位实现：所有启动/操作都返回明确错误，避免静默降级到前台。
pub struct UnavailableSeat {
    id: String,
    kind: SeatKind,
    detail: String,
}

impl UnavailableSeat {
    pub fn new(id: impl Into<String>, kind: SeatKind, detail: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind,
            detail: detail.into(),
        }
    }
}

#[async_trait]
impl SeatSession for UnavailableSeat {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> SeatKind {
        self.kind
    }

    fn status(&self) -> SeatStatus {
        SeatStatus {
            id: self.id.clone(),
            kind: self.kind,
            state: SeatState::Unavailable,
            session_id: None,
            user_visible: false,
            detail: self.detail.clone(),
        }
    }

    async fn start(&self, _request: SeatStartRequest) -> Result<SeatStatus, String> {
        Err(self.detail.clone())
    }

    async fn stop(&self) -> Result<(), String> {
        Err(self.detail.clone())
    }

    async fn observe(&self, _max_width: u32) -> Result<SeatObservation, String> {
        Err(self.detail.clone())
    }

    async fn act(&self, _action: SeatAction) -> Result<SeatActionResult, String> {
        Err(self.detail.clone())
    }
}

/// L1：按窗口创建执行面。Windows 用 WGC `CreateForWindow` 采集 + 窗口消息注入；
/// 其他平台没有实现，`TargetRouter` 会明确报错而不是回退前台。
pub trait WindowOpener: Send + Sync {
    fn open(&self, target: &WindowTarget) -> Result<Arc<dyn SeatSession>, String>;
}

/// 把任务目标解析为可执行面。后续 L1/L2 只需在这里接具体实现。
pub enum ResolvedTarget {
    Foreground,
    /// L1 窗口级：不抬窗、不移动真实指针。
    Window(Arc<dyn SeatSession>),
    /// L2 后台会话。
    Seat(Arc<dyn SeatSession>),
}

/// 目标路由：持有 L2 Seat 与 L1 窗口工厂，二者都没有时对应目标明确失败。
///
/// 注入 `LeaseManager` 后，Seat 目标必须先持有租约；这保证多智能体竞争时
/// 只有一个能真正操作后台桌面。
#[derive(Clone, Default)]
pub struct TargetRouter {
    seat: Option<Arc<dyn SeatSession>>,
    window: Option<Arc<dyn WindowOpener>>,
    leases: Option<Arc<super::lease::LeaseManager>>,
}

impl TargetRouter {
    pub fn new(seat: Option<Arc<dyn SeatSession>>) -> Self {
        Self {
            seat,
            window: None,
            leases: None,
        }
    }

    pub fn with_window_opener(mut self, opener: Arc<dyn WindowOpener>) -> Self {
        self.window = Some(opener);
        self
    }

    pub fn with_leases(mut self, leases: Arc<super::lease::LeaseManager>) -> Self {
        self.leases = Some(leases);
        self
    }

    pub fn leases(&self) -> Option<&Arc<super::lease::LeaseManager>> {
        self.leases.as_ref()
    }

    /// 当前注入的 Seat id（未接线时为 None），供句柄签发使用。
    pub fn seat_id(&self) -> Option<String> {
        self.seat.as_ref().map(|seat| seat.id().to_string())
    }

    /// 注入的 L2 Seat（`rb_seat_*` 使用）。
    pub fn seat(&self) -> Option<&Arc<dyn SeatSession>> {
        self.seat.as_ref()
    }

    pub fn seat_status(&self) -> Option<SeatStatus> {
        self.seat.as_ref().map(|seat| seat.status())
    }

    /// L1 后端是否已接线（UI/审计展示用）。
    pub fn window_wired(&self) -> bool {
        self.window.is_some()
    }

    pub fn window_session(&self, target: &WindowTarget) -> Result<Arc<dyn SeatSession>, String> {
        let opener = self.window.as_ref().ok_or_else(|| {
            format!(
                "窗口执行面 hwnd={} 尚未接线（L1 WindowOpener 未注入）",
                target.hwnd
            )
        })?;
        opener.open(target)
    }

    pub fn resolve(&self, target: &ExecutionTarget) -> Result<ResolvedTarget, String> {
        self.resolve_for(target, "")
    }

    /// 带 owner 的解析：注入租约管理器且 `owner` 非空时，Seat 目标必须持有租约。
    pub fn resolve_for(
        &self,
        target: &ExecutionTarget,
        owner: &str,
    ) -> Result<ResolvedTarget, String> {
        match target {
            ExecutionTarget::Foreground => Ok(ResolvedTarget::Foreground),
            ExecutionTarget::Window(w) => Ok(ResolvedTarget::Window(self.window_session(w)?)),
            ExecutionTarget::Seat(s) => {
                let seat = self.seat.clone().ok_or_else(|| {
                    format!("后台执行面 {} 尚未接线（L2 SeatSession 未注入）", s.id)
                })?;
                if !s.id.is_empty() && seat.id() != s.id.as_str() {
                    return Err(format!(
                        "请求的 Seat {} 与当前注入的 Seat {} 不一致",
                        s.id,
                        seat.id()
                    ));
                }
                if !owner.is_empty()
                    && let Some(leases) = &self.leases
                {
                    leases
                        .validate(seat.id(), owner, None)
                        .map_err(|err| format!("Seat 租约校验失败: {err}"))?;
                }
                Ok(ResolvedTarget::Seat(seat))
            }
        }
    }

    /// 非前台目标对应的执行面；前台返回 `Ok(None)`。
    pub fn session_for(
        &self,
        target: &ExecutionTarget,
    ) -> Result<Option<Arc<dyn SeatSession>>, String> {
        Ok(match self.resolve(target)? {
            ResolvedTarget::Foreground => None,
            ResolvedTarget::Window(session) | ResolvedTarget::Seat(session) => Some(session),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_target_is_foreground() {
        let target = ExecutionTarget::default();
        assert!(target.is_foreground());
        assert_eq!(target.label(), "foreground");
    }

    #[test]
    fn target_labels_are_stable() {
        let window = ExecutionTarget::Window(WindowTarget {
            hwnd: 42,
            pid: Some(7),
            title: Some("Notepad".into()),
        });
        assert_eq!(window.label(), "window(hwnd=42)");
        let seat = ExecutionTarget::Seat(SeatTarget {
            id: "seat-a".into(),
        });
        assert_eq!(seat.label(), "seat(seat-a)");
    }

    #[test]
    fn router_rejects_seat_without_implementation() {
        let router = TargetRouter::new(None);
        let err = router
            .resolve(&ExecutionTarget::Seat(SeatTarget {
                id: "seat-a".into(),
            }))
            .err()
            .unwrap();
        assert!(err.contains("尚未接线"));
    }

    #[tokio::test]
    async fn unavailable_seat_never_falls_back_to_foreground() {
        let seat = UnavailableSeat::new("seat-a", SeatKind::ChildSession, "poC 未完成");
        assert_eq!(seat.status().state, SeatState::Unavailable);
        assert!(seat.status().detail.contains("poC"));
        let err = seat
            .act(SeatAction::Type {
                text: "hello".into(),
            })
            .await
            .unwrap_err();
        assert!(err.contains("poC"));
    }

    #[test]
    fn router_resolves_injected_seat() {
        let seat: Arc<dyn SeatSession> = Arc::new(UnavailableSeat::new(
            "seat-a",
            SeatKind::HiddenDesktop,
            "stub",
        ));
        let router = TargetRouter::new(Some(seat));
        match router
            .resolve(&ExecutionTarget::Seat(SeatTarget {
                id: "seat-a".into(),
            }))
            .unwrap()
        {
            ResolvedTarget::Seat(s) => assert_eq!(s.id(), "seat-a"),
            _ => panic!("应解析为 Seat"),
        }
        assert!(
            router
                .resolve(&ExecutionTarget::Seat(SeatTarget { id: "other".into() }))
                .is_err()
        );
    }

    struct FakeWindowOpener;

    impl WindowOpener for FakeWindowOpener {
        fn open(&self, target: &WindowTarget) -> Result<Arc<dyn SeatSession>, String> {
            Ok(Arc::new(UnavailableSeat::new(
                format!("window-{}", target.hwnd),
                SeatKind::Window,
                "stub",
            )))
        }
    }

    #[test]
    fn router_rejects_window_without_backend() {
        let router = TargetRouter::new(None);
        assert!(!router.window_wired());
        let err = router
            .resolve(&ExecutionTarget::Window(WindowTarget {
                hwnd: 42,
                pid: None,
                title: None,
            }))
            .err()
            .unwrap();
        assert!(err.contains("L1 WindowOpener"));
        assert!(router.session_for(&ExecutionTarget::default()).unwrap().is_none());
    }

    #[test]
    fn router_opens_window_session() {
        let router = TargetRouter::new(None).with_window_opener(Arc::new(FakeWindowOpener));
        assert!(router.window_wired());
        let session = router
            .session_for(&ExecutionTarget::Window(WindowTarget {
                hwnd: 42,
                pid: None,
                title: None,
            }))
            .unwrap()
            .unwrap();
        assert_eq!(session.id(), "window-42");
        assert_eq!(session.kind(), SeatKind::Window);
        match router
            .resolve(&ExecutionTarget::Window(WindowTarget {
                hwnd: 42,
                pid: None,
                title: None,
            }))
            .unwrap()
        {
            ResolvedTarget::Window(_) => {}
            _ => panic!("应解析为 Window"),
        }
    }

    #[test]
    fn seat_requires_lease_when_manager_present() {
        let leases = Arc::new(super::super::lease::LeaseManager::default());
        let seat: Arc<dyn SeatSession> = Arc::new(UnavailableSeat::new(
            "seat-a",
            SeatKind::ChildSession,
            "stub",
        ));
        let router = TargetRouter::new(Some(seat)).with_leases(leases.clone());
        let target = ExecutionTarget::Seat(SeatTarget {
            id: "seat-a".into(),
        });

        let err = router.resolve_for(&target, "agent-a").err().unwrap();
        assert!(err.contains("租约"), "{err}");

        leases
            .try_acquire(&super::super::lease::LeaseRequest::new(
                "seat-a", "agent-a", "task-a",
            ))
            .unwrap();
        assert!(router.resolve_for(&target, "agent-a").is_ok());
        // 别人持有租约时，非持有者被拒。
        assert!(router.resolve_for(&target, "agent-b").is_err());
        // 内部无 owner 调用不走租约（UI/审计读取）。
        assert!(router.resolve(&target).is_ok());
        assert_eq!(router.seat_id().as_deref(), Some("seat-a"));
    }

    #[test]
    fn empty_seat_id_means_current_seat() {
        let seat: Arc<dyn SeatSession> = Arc::new(UnavailableSeat::new(
            "seat-a",
            SeatKind::ChildSession,
            "stub",
        ));
        let router = TargetRouter::new(Some(seat));
        match router
            .resolve(&ExecutionTarget::Seat(SeatTarget { id: String::new() }))
            .unwrap()
        {
            ResolvedTarget::Seat(s) => assert_eq!(s.id(), "seat-a"),
            _ => panic!("应解析为当前 Seat"),
        }
    }
}
