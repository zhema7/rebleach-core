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

/// Seat 的实现形态。Windows 侧后续可对应隐藏桌面或 Child Session。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatKind {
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

/// 把任务目标解析为可执行面。后续 L1/L2 只需在这里接具体实现。
pub enum ResolvedTarget {
    Foreground,
    Window(WindowTarget),
    Seat(Arc<dyn SeatSession>),
}

pub struct TargetRouter {
    seat: Option<Arc<dyn SeatSession>>,
}

impl TargetRouter {
    pub fn new(seat: Option<Arc<dyn SeatSession>>) -> Self {
        Self { seat }
    }

    pub fn resolve(&self, target: &ExecutionTarget) -> Result<ResolvedTarget, String> {
        match target {
            ExecutionTarget::Foreground => Ok(ResolvedTarget::Foreground),
            ExecutionTarget::Window(w) => Ok(ResolvedTarget::Window(w.clone())),
            ExecutionTarget::Seat(s) => {
                let seat = self.seat.clone().ok_or_else(|| {
                    format!("后台执行面 {} 尚未接线（L2 SeatSession 未注入）", s.id)
                })?;
                if seat.id() != s.id {
                    return Err(format!(
                        "请求的 Seat {} 与当前注入的 Seat {} 不一致",
                        s.id,
                        seat.id()
                    ));
                }
                Ok(ResolvedTarget::Seat(seat))
            }
        }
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
}
