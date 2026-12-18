// AI 智能体工具运行时：会话门面、权限审批、审计、MCP 与模型循环。
// 该模块只在 controller 构建中启用，agent 安装包不包含智能体能力。

pub mod bridge;
pub mod model;
pub mod policy;
pub mod tools;
pub mod vision;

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
    /// 最近一次真正看到远程画面的时刻（rb_screenshot / rb_observe 成功）
    last_observed: Option<Instant>,
    /// 最近一次改变远程状态的动作时刻（点击/输入/按键/滚轮/命令等）
    last_action: Option<Instant>,
}

/// 任务内「观测 → 动作 → 再观测」的时序记录。
/// rb_done 据此校验模型声称的 verified，不允许在没有新画面时宣称结果已验证。
#[derive(Debug, Clone, Copy)]
pub struct ObservationStatus {
    pub observed_age: Option<Duration>,
    pub action_age: Option<Duration>,
    /// 最近一次观测发生在最近一次动作之后，且不超过 `OBSERVATION_FRESH`
    pub fresh_after_action: bool,
}

/// 判定「刚看过画面」的时间窗：超过这个时长的观测不足以支撑完成声明。
pub const OBSERVATION_FRESH: Duration = Duration::from_secs(45);

#[derive(Clone)]
pub struct TaskControl {
    pub id: String,
    pub cancel: watch::Sender<bool>,
    pub started: Instant,
}

#[derive(Clone, Default)]
pub struct AgentRuntime {
    inner: Arc<Mutex<RuntimeInner>>,
    /// 内置模型与外部 MCP 共用，保证同一桌面的自动操作严格串行。
    operation: Arc<tokio::sync::Mutex<()>>,
}

impl AgentRuntime {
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
        g.last_observed = None;
        g.last_action = None;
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
        audit_record(&event);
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

    pub fn request_approval(
        &self,
        req: ApprovalRequest,
    ) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.inner.lock().pending.push(PendingApproval { request: req, tx });
        rx
    }

    pub fn pending_approvals(&self) -> Vec<ApprovalRequest> {
        self.inner.lock().pending.iter().map(|p| p.request.clone()).collect()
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
            g.approvals.push((p.request.task_id.clone(), p.request.tool.clone()));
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
        audit_record(&event);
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

    /// 记录一次有效观测（看到了远程画面）。
    pub fn note_observation(&self) {
        self.inner.lock().last_observed = Some(Instant::now());
    }

    /// 记录一次改变远程状态的动作。
    pub fn note_action(&self) {
        self.inner.lock().last_action = Some(Instant::now());
    }

    pub fn observation_status(&self) -> ObservationStatus {
        let g = self.inner.lock();
        let observed_age = g.last_observed.map(|t| t.elapsed());
        let action_age = g.last_action.map(|t| t.elapsed());
        let fresh_after_action = match (g.last_observed, g.last_action) {
            (Some(seen), Some(act)) => seen >= act && seen.elapsed() <= OBSERVATION_FRESH,
            (Some(seen), None) => seen.elapsed() <= OBSERVATION_FRESH,
            (None, _) => false,
        };
        ObservationStatus {
            observed_age,
            action_age,
            fresh_after_action,
        }
    }
}

pub struct ToolContext {
    pub session: Arc<dyn AgentSession>,
    pub runtime: AgentRuntime,
    pub task: Option<TaskControl>,
    /// 外部 MCP 每次 stdio 进程的授权范围；内置模型为 None。
    pub external_task_id: Option<String>,
    pub settings: AiSettings,
    pub shots_dir: std::path::PathBuf,
}

impl ToolContext {
    pub fn device_id(&self) -> String {
        self.session.peer_id().unwrap_or_else(|| "unknown".into())
    }

    /// `force` 非空表示规则层判定的高危动作（如格式化磁盘、删除系统项），
    /// 即使 full_auto 也必须人工确认——这是"双层安全"里不依赖模型判断的一层。
    pub async fn approve_with(
        &self,
        tool: &str,
        risk: &str,
        summary: String,
        args: Value,
        force: Option<&str>,
    ) -> Result<(), String> {
        let _ = risk;
        let risk_enum = match risk {
            "high" => policy::Risk::High,
            "normal" => policy::Risk::Normal,
            _ => policy::Risk::Read,
        };
        if force.is_none() && !policy::should_confirm(self.settings.permission_mode, risk_enum) {
            return Ok(());
        }
        let summary = match force {
            Some(reason) => format!("{summary}｜⚠️ 高危操作（{reason}），必须人工确认"),
            None => summary,
        };
        let Some(task) = self.task.as_ref() else {
            // MCP 没有内置任务时仍需审批；使用每次连接独立的任务 ID。
            let task_id = self.external_task_id.clone().unwrap_or_else(|| "mcp-external".into());
            return self.approve_external(&task_id, tool, risk, summary, args).await;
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
        self.runtime.push_event(&task.id, "approval_request", json!({ "request": audit_req }));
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
        self.runtime.push_event(&task_id, "approval_request", json!({ "request": audit_req }));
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

fn audit_record(event: &Value) {
    // 审计只保存已脱敏的事件；截图 base64 和完整命令不会进入这里。
    let Ok(dir) = crate::ctlcfg::config_dir() else { return };
    if std::fs::create_dir_all(&dir).is_err() { return; }
    let path = dir.join("agent-audit.jsonl");
    if std::fs::metadata(&path).map(|m| m.len() > 8 * 1024 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir.join("agent-audit.1.jsonl"));
    }
    let Ok(mut line) = serde_json::to_string(event) else { return };
    line.push('\n');
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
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
                    let count = obj.get(key).and_then(|x| x.as_str()).map(|s| s.chars().count());
                    obj.insert(key.into(), json!(count.map(|n| format!("<{n} 个字符>")).unwrap_or_else(|| "******".into())));
                } else {
                    obj.insert(key.into(), json!("******"));
                }
            }
        }
        if tool == "rb_type" {
            if let Some(n) = obj.get("text").and_then(|x| x.as_str()).map(|s| s.chars().count()) {
                obj.insert("text".into(), json!(format!("<{n} 个字符>")));
            }
        }
    }
    v
}
