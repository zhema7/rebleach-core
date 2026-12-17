// AI 智能体工具运行时：会话门面、权限审批、审计、MCP 与模型循环。
// 该模块只在 controller 构建中启用，agent 安装包不包含智能体能力。

pub mod audit;
pub mod bridge;
pub mod grant;
pub mod handles;
pub mod lease;
pub mod mcp;
pub mod model;
pub mod platform;
pub mod policy;
pub mod target;
pub mod tools;
pub mod uia;
pub mod vision;
#[cfg(windows)]
pub mod windows_l1;
#[cfg(windows)]
pub mod windows_l2;
#[cfg(windows)]
pub mod windows_uia;

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

use crate::ai::tools::AgentSession;

pub const MAX_AGENT_STEPS: u32 = 40;
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    FullAuto,
    HighRiskConfirm,
    EveryStepConfirm,
}

impl Default for PermissionMode {
    fn default() -> Self {
        Self::HighRiskConfirm
    }
}

impl PermissionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FullAuto => "full_auto",
            Self::HighRiskConfirm => "high_risk_confirm",
            Self::EveryStepConfirm => "every_step_confirm",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "full_auto" => Self::FullAuto,
            "every_step_confirm" => Self::EveryStepConfirm,
            _ => Self::HighRiskConfirm,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiSettings {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_true")]
    pub vision: bool,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
    #[serde(default = "default_true")]
    pub send_screenshots: bool,
}

fn default_true() -> bool {
    true
}

fn default_max_steps() -> u32 {
    25
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            model: String::new(),
            api_key: String::new(),
            vision: true,
            permission_mode: PermissionMode::default(),
            max_steps: default_max_steps(),
            send_screenshots: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: String,
    pub task_id: String,
    pub device_id: String,
    pub tool: String,
    pub risk: String,
    pub summary: String,
    pub args: Value,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalDecision {
    pub id: String,
    pub approved: bool,
    /// 同一任务内，同类高风险工具是否不再询问。
    #[serde(default)]
    pub remember: bool,
}

struct PendingApproval {
    request: ApprovalRequest,
    tx: oneshot::Sender<bool>,
}

#[derive(Default)]
pub struct RuntimeInner {
    task: Option<TaskControl>,
    pending: Vec<PendingApproval>,
    approvals: Vec<(String, String)>,
    events: Vec<Value>,
    next_event_seq: usize,
}

#[derive(Clone)]
pub struct TaskControl {
    pub id: String,
    pub cancel: watch::Sender<bool>,
    pub started: Instant,
}

#[derive(Clone)]
pub struct AgentRuntime {
    inner: Arc<Mutex<RuntimeInner>>,
    /// 内置模型与外部 MCP 共用，保证同一桌面的自动操作严格串行。
    operation: Arc<tokio::sync::Mutex<()>>,
    audit: Arc<dyn audit::AuditSink>,
}

impl Default for AgentRuntime {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RuntimeInner::default())),
            operation: Arc::new(tokio::sync::Mutex::new(())),
            audit: audit::default_sink(),
        }
    }
}

impl AgentRuntime {
    /// 测试或宿主自定义审计管线时使用。
    pub fn with_audit_sink(audit: Arc<dyn audit::AuditSink>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(RuntimeInner::default())),
            operation: Arc::new(tokio::sync::Mutex::new(())),
            audit,
        }
    }

    pub fn start_task(&self) -> Result<TaskControl, String> {
        let mut g = self.inner.lock();
        if g.task.is_some() {
            return Err("上一个智能体任务尚未完全停止，请稍候再开始".into());
        }
        let (cancel, _) = watch::channel(false);
        let task = TaskControl {
            id: Uuid::new_v4().to_string(),
            cancel,
            started: Instant::now(),
        };
        g.task = Some(task.clone());
        g.approvals.clear();
        g.events.clear();
        g.next_event_seq = 0;
        Ok(task)
    }

    pub fn finish_task(&self, id: &str) {
        let mut g = self.inner.lock();
        if g.task.as_ref().is_some_and(|t| t.id == id) {
            g.task = None;
        } else {
            // 旧任务结束时不能清掉新任务的审批或状态。
            return;
        }
        let pending: Vec<_> = g
            .pending
            .extract_if(.., |p| p.request.task_id == id)
            .collect();
        drop(g);
        for p in pending {
            let _ = p.tx.send(false);
        }
    }

    fn remove_pending(&self, id: &str) -> Option<PendingApproval> {
        let mut g = self.inner.lock();
        let pos = g.pending.iter().position(|p| p.request.id == id)?;
        Some(g.pending.remove(pos))
    }

    fn reject_pending(&self, id: &str) {
        if let Some(p) = self.remove_pending(id) {
            let _ = p.tx.send(false);
        }
    }

    pub fn stop_task(&self) {
        let mut g = self.inner.lock();
        if let Some(t) = g.task.as_ref() {
            let _ = t.cancel.send(true);
        }
        let pending = std::mem::take(&mut g.pending);
        drop(g);
        for p in pending {
            let _ = p.tx.send(false);
        }
    }

    pub fn active_task(&self) -> Option<TaskControl> {
        self.inner.lock().task.clone()
    }

    pub fn is_cancelled(&self, task: &TaskControl) -> bool {
        *task.cancel.borrow()
    }

    pub fn push_event(&self, task_id: &str, kind: &str, data: Value) {
        let mut g = self.inner.lock();
        g.next_event_seq += 1;
        let seq = g.next_event_seq;
        let event = json!({
            "seq": seq,
            "task_id": task_id,
            "kind": kind,
            "ts": now_ms(),
            "data": data,
        });
        g.events.push(event.clone());
        if g.events.len() > 500 {
            g.events.remove(0);
        }
        drop(g);
        self.audit.record(&event);
    }

    pub fn events_since(&self, after: usize) -> (Vec<Value>, usize) {
        let g = self.inner.lock();
        let next = g.next_event_seq;
        let events = g
            .events
            .iter()
            .filter(|e| e.get("seq").and_then(|v| v.as_u64()).unwrap_or(0) > after as u64)
            .cloned()
            .collect();
        (events, next)
    }

    pub fn request_approval(&self, req: ApprovalRequest) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.inner
            .lock()
            .pending
            .push(PendingApproval { request: req, tx });
        rx
    }

    pub fn pending_approvals(&self) -> Vec<ApprovalRequest> {
        self.inner
            .lock()
            .pending
            .iter()
            .map(|p| p.request.clone())
            .collect()
    }

    pub fn decide(&self, decision: ApprovalDecision) -> Result<(), String> {
        let mut g = self.inner.lock();
        let pos = g
            .pending
            .iter()
            .position(|p| p.request.id == decision.id)
            .ok_or("审批请求不存在或已超时")?;
        let p = g.pending.remove(pos);
        if decision.approved && decision.remember && p.request.tool != "rb_exec" {
            g.approvals
                .push((p.request.task_id.clone(), p.request.tool.clone()));
        }
        let approved = decision.approved;
        let event = json!({
            "task_id": p.request.task_id,
            "kind": "approval_decision",
            "ts": now_ms(),
            "data": { "id": p.request.id, "approved": approved, "remember": decision.remember },
        });
        g.next_event_seq += 1;
        let event = {
            let mut event = event;
            event["seq"] = json!(g.next_event_seq);
            event
        };
        g.events.push(event.clone());
        let tx = p.tx;
        drop(g);
        let _ = tx.send(approved);
        self.audit.record(&event);
        Ok(())
    }

    pub fn remembered(&self, task_id: &str, tool: &str) -> bool {
        self.inner
            .lock()
            .approvals
            .iter()
            .any(|(t, n)| t == task_id && n == tool)
    }

    pub async fn lock_operation(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.operation.lock().await
    }

    pub fn reset_connection(&self) {
        self.stop_task();
    }
}

/// 审批由谁完成：
/// - `Runtime`：现有行为，走控制器 UI / 120s 超时；
/// - `Preapproved`：MCP MRTR 或任务 Grant 已批准，直接执行；
/// - `Denied`：端侧策略/用户拒绝，工具必须返回错误。
#[derive(Debug, Clone, Default)]
pub enum ApprovalMode {
    #[default]
    Runtime,
    Preapproved,
    Denied(String),
}

pub struct ToolContext {
    pub session: Arc<dyn AgentSession>,
    pub runtime: AgentRuntime,
    pub task: Option<TaskControl>,
    /// 外部 MCP 每次 stdio 进程的授权范围；内置模型为 None。
    pub external_task_id: Option<String>,
    pub settings: AiSettings,
    pub shots_dir: std::path::PathBuf,
    /// 本次动作的目标执行面。默认前台，保持现有工具行为。
    pub target: target::ExecutionTarget,
    /// L1 窗口 / L2 Seat 的执行面路由；未接线时对应目标明确失败。
    pub router: target::TargetRouter,
    /// 任务级授权；None 表示走旧行为，仅用于兼容，不是推荐路径。
    pub grant: Option<Arc<grant::TaskGrant>>,
    pub approval: ApprovalMode,
    /// 目标/元素句柄签发器；MCP 与本地 UI 共用同一实例。
    pub handles: Arc<handles::HandleIssuer>,
    /// Seat 租约；多智能体竞争时排队。
    pub leases: Arc<lease::LeaseManager>,
    /// 可写回的目标槽；`rb_target_select` 用它改变后续调用的默认目标。
    pub target_slot: Option<Arc<Mutex<target::ExecutionTarget>>>,
    /// 当前调用方标识，作为句柄归属与租约 owner。
    pub client_id: String,
}

impl ToolContext {
    pub fn device_id(&self) -> String {
        self.session.peer_id().unwrap_or_else(|| "unknown".into())
    }

    /// 句柄解析出的目标可以替换本次调用的执行面，其余上下文保持不变。
    pub fn with_target(&self, target: target::ExecutionTarget) -> Self {
        Self {
            session: self.session.clone(),
            runtime: self.runtime.clone(),
            task: self.task.clone(),
            external_task_id: self.external_task_id.clone(),
            settings: self.settings.clone(),
            shots_dir: self.shots_dir.clone(),
            target,
            router: self.router.clone(),
            grant: self.grant.clone(),
            approval: self.approval.clone(),
            handles: self.handles.clone(),
            leases: self.leases.clone(),
            target_slot: self.target_slot.clone(),
            client_id: self.client_id.clone(),
        }
    }

    /// 句柄/租约产生的事件写入审计链；工具调用结束时统一 flush。
    pub fn flush_side_effects(&self) {
        let task_id = self
            .external_task_id
            .clone()
            .or_else(|| self.task.as_ref().map(|t| t.id.clone()))
            .unwrap_or_else(|| "mcp-external".into());
        for event in self.handles.drain_audit() {
            self.runtime.push_event(&task_id, "handle", event);
        }
        for event in self.leases.drain_events() {
            self.runtime.push_event(&task_id, "lease", event);
        }
    }

    pub async fn approve(
        &self,
        tool: &str,
        risk: &str,
        summary: String,
        args: Value,
    ) -> Result<(), String> {
        if let ApprovalMode::Denied(reason) = &self.approval {
            return Err(reason.clone());
        }
        let risk_enum = policy::Risk::parse(risk).unwrap_or(policy::Risk::High);
        // Grant 是硬边界：即使外部 MRTR 已批准，也不能越过任务范围。
        if let Some(grant) = &self.grant {
            grant
                .check(tool, risk_enum, &self.target, now_ms())
                .map_err(|err| err.to_string())?;
        }
        if matches!(&self.approval, ApprovalMode::Preapproved) {
            return Ok(());
        }
        if !policy::should_confirm(self.settings.permission_mode, risk_enum) {
            return Ok(());
        }
        let Some(task) = self.task.as_ref() else {
            // MCP 没有内置任务时仍需审批；使用每次连接独立的任务 ID。
            let task_id = self
                .external_task_id
                .clone()
                .unwrap_or_else(|| "mcp-external".into());
            return self
                .approve_external(&task_id, tool, risk, summary, args)
                .await;
        };
        if self.runtime.is_cancelled(task) {
            return Err("任务已停止".into());
        }
        if self.runtime.remembered(&task.id, tool) {
            return Ok(());
        }
        let req = ApprovalRequest {
            id: Uuid::new_v4().to_string(),
            task_id: task.id.clone(),
            device_id: self.device_id(),
            tool: tool.into(),
            risk: risk.into(),
            summary,
            args,
            created_at: now_ms(),
        };
        let mut audit_req = req.clone();
        audit_req.args = redacted_args(&audit_req.tool, audit_req.args);
        self.runtime.push_event(
            &task.id,
            "approval_request",
            json!({ "request": audit_req }),
        );
        let rx = self.runtime.request_approval(req.clone());
        let mut cancel_rx = task.cancel.subscribe();
        let timeout = tokio::time::sleep(APPROVAL_TIMEOUT);
        tokio::pin!(timeout);
        let approved = tokio::select! {
            decision = rx => decision.map_err(|_| "审批已取消".to_string())?,
            _ = &mut timeout => {
                self.runtime.reject_pending(&req.id);
                return Err("等待用户确认超时，操作未执行".into());
            }
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    self.runtime.reject_pending(&req.id);
                    return Err("任务已停止，操作未执行".into());
                }
                false
            }
        };
        if approved {
            Ok(())
        } else {
            Err("用户拒绝了该操作".into())
        }
    }

    async fn approve_external(
        &self,
        task_id: &str,
        tool: &str,
        risk: &str,
        summary: String,
        args: Value,
    ) -> Result<(), String> {
        if self.runtime.remembered(task_id, tool) {
            return Ok(());
        }
        let req = ApprovalRequest {
            id: Uuid::new_v4().to_string(),
            task_id: task_id.to_string(),
            device_id: self.device_id(),
            tool: tool.into(),
            risk: risk.into(),
            summary,
            args,
            created_at: now_ms(),
        };
        let mut audit_req = req.clone();
        audit_req.args = redacted_args(&audit_req.tool, audit_req.args);
        self.runtime.push_event(
            &task_id,
            "approval_request",
            json!({ "request": audit_req }),
        );
        let rx = self.runtime.request_approval(req.clone());
        match tokio::time::timeout(APPROVAL_TIMEOUT, rx).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err("用户拒绝了该操作".into()),
            Ok(Err(_)) => Err("审批已取消".into()),
            Err(_) => {
                self.runtime.reject_pending(&req.id);
                Err("等待用户确认超时，操作未执行".into())
            }
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 句柄里的目标描述 → 执行面目标。工具层与本地桥共用，避免两处漂移。
pub fn target_from_handle_meta(
    claims: &handles::HandleClaims,
) -> Result<target::ExecutionTarget, String> {
    use handles::HandleKind;
    use target::{ExecutionTarget, SeatTarget, WindowTarget};
    let meta = &claims.meta;
    match claims.kind {
        HandleKind::Target => {
            let surface = meta
                .get("surface")
                .and_then(Value::as_str)
                .unwrap_or("window");
            match surface {
                "foreground" => Ok(ExecutionTarget::Foreground),
                "seat" => {
                    let id = meta
                        .get("seat_id")
                        .and_then(Value::as_str)
                        .ok_or("Seat 句柄缺少 seat_id")?;
                    Ok(ExecutionTarget::Seat(SeatTarget { id: id.into() }))
                }
                _ => {
                    let hwnd = meta
                        .get("hwnd")
                        .and_then(Value::as_u64)
                        .ok_or("窗口句柄缺少 hwnd")?;
                    Ok(ExecutionTarget::Window(WindowTarget {
                        hwnd,
                        pid: meta.get("pid").and_then(Value::as_u64).map(|v| v as u32),
                        title: meta
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    }))
                }
            }
        }
        HandleKind::Seat => {
            let id = meta
                .get("seat_id")
                .and_then(Value::as_str)
                .ok_or("Seat 句柄缺少 seat_id")?;
            Ok(ExecutionTarget::Seat(SeatTarget { id: id.into() }))
        }
        HandleKind::Element => {
            Err("元素句柄不能作为执行目标；请用 rb_ui_invoke / rb_ui_set_value".into())
        }
    }
}

pub fn redacted_args(tool: &str, args: Value) -> Value {
    let mut v = args;
    if let Some(obj) = v.as_object_mut() {
        for key in ["password", "api_key", "token", "text", "command"] {
            if obj.contains_key(key) {
                if key == "command" {
                    if let Some(s) = obj.get_mut(key).and_then(|x| x.as_str()) {
                        // 审计保留可判断风险的命令前缀，但不记录完整参数/输出。
                        let mut short: String = s.chars().take(80).collect();
                        if s.chars().count() > 80 {
                            short.push('…');
                        }
                        obj.insert(key.into(), json!(short));
                    }
                } else if key == "text" {
                    let count = obj
                        .get(key)
                        .and_then(|x| x.as_str())
                        .map(|s| s.chars().count());
                    obj.insert(
                        key.into(),
                        json!(
                            count
                                .map(|n| format!("<{n} 个字符>"))
                                .unwrap_or_else(|| "******".into())
                        ),
                    );
                } else {
                    obj.insert(key.into(), json!("******"));
                }
            }
        }
        if tool == "rb_type" {
            if let Some(n) = obj
                .get("text")
                .and_then(|x| x.as_str())
                .map(|s| s.chars().count())
            {
                obj.insert("text".into(), json!(format!("<{n} 个字符>")));
            }
        }
    }
    v
}
