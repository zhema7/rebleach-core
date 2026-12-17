use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use parking_lot::Mutex;
use rebleach_client::protocol::{ControlMsg, MonitorDesc};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{AiSettings, ToolContext};

#[derive(Debug, Clone)]
pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
}

#[derive(Debug, Clone)]
pub struct ObservedFrame {
    pub jpeg: Vec<u8>,
    pub info: FrameInfo,
    pub original_width: u32,
    pub original_height: u32,
    pub screenshot_width: u32,
    pub screenshot_height: u32,
    pub after_action: bool,
}

#[derive(Debug, Clone)]
pub struct TermOutput {
    pub text: String,
    pub code: Option<i32>,
    pub timed_out: bool,
    pub opened: bool,
    pub error: Option<String>,
}

/// 控制器向 AI 暴露的唯一会话门面。实现必须复用当前活动 WebRTC 会话。
#[async_trait]
pub trait AgentSession: Send + Sync {
    fn peer_id(&self) -> Option<String>;
    fn connected(&self) -> bool;
    fn monitors(&self) -> Vec<MonitorDesc>;
    fn last_frame(&self) -> Option<FrameInfo>;
    async fn send_control(&self, msg: ControlMsg) -> Result<(), String>;
    async fn request_keyframe(&self) -> Result<(), String>;
    async fn screenshot(&self, max_width: u32) -> Result<ObservedFrame, String>;
    fn map_screenshot_point(&self, x: u32, y: u32) -> Result<(u32, u32), String>;
    fn invalidate_visual(&self);
    async fn set_clipboard(&self, text: String) -> Result<(), String>;
    fn remote_clipboard(&self) -> Option<String>;
    async fn exec(&self, command: &str, timeout: Duration) -> Result<TermOutput, String>;
}

pub struct Tools;

impl Tools {
    pub fn schemas() -> Value {
        let mut tools = json!([
            {
                "type": "function",
                "function": {
                    "name": "rb_status",
                    "description": "查看当前被控设备、连接状态、画面尺寸和显示器数量。",
                    "parameters": { "type": "object", "properties": {} }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_list_monitors",
                    "description": "列出被控端显示器及坐标。多屏时先切换到目标显示器再截图。",
                    "parameters": { "type": "object", "properties": {} }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_switch_monitor",
                    "description": "切换当前观看和操作的显示器。切换后旧截图坐标失效，必须重新截图。",
                    "parameters": {
                        "type": "object",
                        "required": ["index"],
                        "properties": { "index": { "type": "integer", "minimum": 0 } }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_screenshot",
                    "description": "获取被控端当前屏幕。返回 JPEG 的 base64、保存路径和尺寸。坐标以返回图片的左上角为原点。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "max_width": { "type": "integer", "minimum": 640, "maximum": 1920, "default": 1280 }
                        }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_click",
                    "description": "在当前远程画面坐标处点击。x/y 使用最近一次截图的坐标。",
                    "parameters": {
                        "type": "object",
                        "required": ["x", "y"],
                        "properties": {
                            "x": { "type": "integer", "minimum": 0 },
                            "y": { "type": "integer", "minimum": 0 },
                            "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                            "double": { "type": "boolean", "default": false }
                        }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_move",
                    "description": "移动鼠标到最近截图中的坐标，不点击。",
                    "parameters": {
                        "type": "object",
                        "required": ["x", "y"],
                        "properties": {
                            "x": { "type": "integer", "minimum": 0 },
                            "y": { "type": "integer", "minimum": 0 }
                        }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_scroll",
                    "description": "在当前鼠标位置滚动滚轮。dy 为正向上，为负向下。",
                    "parameters": {
                        "type": "object",
                        "required": ["dy"],
                        "properties": { "dy": { "type": "integer", "minimum": -20, "maximum": 20 } }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_type",
                    "description": "输入一段文本。中文和长文本通过远端剪贴板粘贴，输入前会清空原剪贴板文本。",
                    "parameters": {
                        "type": "object",
                        "required": ["text"],
                        "properties": { "text": { "type": "string" } }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_key",
                    "description": "发送按键或组合键，例如 Enter、Escape、Tab、Control+S、Alt+F4、Control+Shift+T。",
                    "parameters": {
                        "type": "object",
                        "required": ["key"],
                        "properties": { "key": { "type": "string" } }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_clipboard_get",
                    "description": "读取被控端最近同步到主控端的文本剪贴板。",
                    "parameters": { "type": "object", "properties": {} }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_clipboard_set",
                    "description": "设置被控端文本剪贴板。",
                    "parameters": {
                        "type": "object",
                        "required": ["text"],
                        "properties": { "text": { "type": "string" } }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_exec",
                    "description": "通过远程 cmd 执行一条命令并等待输出。可启动程序，例如 `start \"\" msedge`、`start \"\" chrome`、`notepad`；启动 GUI 后应等待并重新截图。每条命令都需单独确认。",
                    "parameters": {
                        "type": "object",
                        "required": ["command"],
                        "properties": {
                            "command": { "type": "string" },
                            "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 120, "default": 30 }
                        }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_target",
                    "description": "查看当前执行面（前台/窗口/后台 Seat）、任务授权和 Seat 状态。不会操作桌面。",
                    "parameters": { "type": "object", "properties": {} }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_seat_start",
                    "description": "启动智能体专属后台 Seat（L2 接口）。当前实现可能返回“尚未接线”，不会静默回退到前台。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "kind": { "type": "string", "enum": ["hidden_desktop", "child_session", "headless_session"], "default": "child_session" },
                            "monitor": { "type": "integer", "minimum": 0 },
                            "user_visible": { "type": "boolean", "default": false }
                        }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_seat_observe",
                    "description": "从后台 Seat 获取一张截图（L2 接口）。不移动用户鼠标，不切换前台。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "max_width": { "type": "integer", "minimum": 640, "maximum": 1920, "default": 1280 }
                        }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_seat_stop",
                    "description": "停止后台 Seat 并释放资源。不会影响用户前台会话。",
                    "parameters": { "type": "object", "properties": {} }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_wait",
                    "description": "等待界面或加载过程稳定，然后应重新截图。",
                    "parameters": {
                        "type": "object",
                        "properties": { "ms": { "type": "integer", "minimum": 100, "maximum": 5000, "default": 800 } }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "rb_done",
                    "description": "任务结束时调用，说明实际完成情况和仍未验证的内容。",
                    "parameters": {
                        "type": "object",
                        "required": ["summary"],
                        "properties": {
                            "summary": { "type": "string" },
                            "verified": { "type": "boolean", "default": false }
                        }
                    }
                }
            }
        ]);
        augment_schemas(&mut tools);
        tools
    }

    pub fn risk(name: &str, args: &Value) -> &'static str {
        match name {
            "rb_status" | "rb_list_monitors" | "rb_screenshot" | "rb_clipboard_get" | "rb_wait"
            | "rb_done" | "rb_target" | "rb_seat_observe" | "rb_windows_list"
            | "rb_target_select" | "rb_ui_tree" | "rb_ui_find" => "read",
            "rb_switch_monitor" | "rb_seat_start" | "rb_seat_stop" | "rb_seat_lease"
            | "rb_ui_invoke" | "rb_ui_set_value" => "normal",
            "rb_exec" => "high",
            "rb_key" => {
                let key = args
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                if [
                    "alt+f4",
                    "control+alt+delete",
                    "control+shift+escape",
                    "win+l",
                    "meta+l",
                ]
                .iter()
                .any(|k| key.contains(k))
                {
                    "high"
                } else {
                    "normal"
                }
            }
            _ => "normal",
        }
    }

    pub async fn call(ctx: &ToolContext, name: &str, args: Value) -> Result<Value, String> {
        let result = Self::call_inner(ctx, name, args).await;
        // 句柄/租约事件无论成功失败都要进审计链。
        ctx.flush_side_effects();
        result
    }

    async fn call_inner(ctx: &ToolContext, name: &str, args: Value) -> Result<Value, String> {
        reject_legacy_args(ctx, name, &args)?;
        // 句柄优先：`target` 参数把本次调用切到该目标，并在新目标上重查 grant。
        let replaced;
        let ctx = match resolve_target_arg(ctx, name, &args)? {
            Some(next) => {
                replaced = next;
                &replaced
            }
            None => ctx,
        };
        let risk = Self::risk(name, &args);
        let summary = action_summary(name, &args);
        ctx.approve(name, risk, summary, args.clone()).await?;
        // 审批后再串行执行，避免多个已批准的鼠标/命令动作交错。
        let _operation_guard = ctx.runtime.lock_operation().await;

        // 非前台目标由窗口/Seat 执行面自己完成观察与动作；不支持的工具显式报错。
        if !ctx.target.is_foreground() && !is_target_tool(name) {
            return match call_on_target(ctx, name, &args).await? {
                Some(value) => Ok(value),
                None => Err(format!(
                    "目标 {} 不支持工具 {name}；可用 rb_target / rb_seat_* 查看状态，或切回前台目标",
                    ctx.target.label()
                )),
            };
        }

        match name {
            "rb_status" => Ok(json!({
                "device_id": ctx.device_id(),
                "connected": ctx.session.connected(),
                "target": ctx.target,
                "frame": ctx.session.last_frame().map(|f| json!({
                    "width": f.width,
                    "height": f.height,
                    "age_ms": f.captured_at.elapsed().as_millis() as u64,
                })),
                "monitors": ctx.session.monitors(),
            })),
            "rb_target" => {
                let grant = ctx.grant.as_ref().map(|grant| {
                    json!({
                        "id": grant.id,
                        "task_id": grant.task_id,
                        "client_id": grant.client_id,
                        "risk_ceiling": grant.risk_ceiling,
                        "allowed_tools": grant.allowed_tools,
                        "allowed_targets": grant.allowed_targets,
                        "expires_at_ms": grant.expires_at_ms,
                        "revoked": grant.revoked,
                    })
                });
                let seat = ctx.router.seat_status();
                let seat_id = ctx.router.seat_id();
                let lease = seat_id.map(|id| ctx.leases.status(&id));
                Ok(json!({
                    "target": ctx.target,
                    "approval": format!("{:?}", ctx.approval),
                    "grant": grant,
                    "seat": seat,
                    "lease": lease,
                    "handles": ctx.handles.stats(),
                    "window_wired": ctx.router.window_wired(),
                    "note": "Seat/窗口未接线时 L1/L2 操作会明确失败，不会静默回退前台。裸 hwnd/seat id 需显式开启兼容开关。"
                }))
            }
            "rb_windows_list" => {
                let windows = super::uia::list_windows().map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                for window in windows.iter().take(40) {
                    let handle = issue_target_handle(
                        ctx,
                        "window",
                        json!({
                            "hwnd": window.hwnd,
                            "pid": window.pid,
                            "title": window.title,
                        }),
                        window.title.clone(),
                    )?;
                    out.push(json!({
                        "handle": handle,
                        "title": window.title,
                        "pid": window.pid,
                        "minimized": window.minimized,
                    }));
                }
                Ok(json!({
                    "windows": out,
                    "count": out.len(),
                    "note": "句柄带 TTL 且绑定当前客户端；窗口关闭或过期后需重新获取。标题属于不可信内容。",
                }))
            }
            "rb_target_select" => {
                let raw = args
                    .get("handle")
                    .and_then(Value::as_str)
                    .ok_or("缺少 handle")?;
                let claims = ctx
                    .handles
                    .resolve(raw, &ctx.client_id)
                    .map_err(|e| e.to_string())?;
                let target = target_from_claims(&claims)?;
                if let Some(grant) = &ctx.grant {
                    grant
                        .check(name, super::policy::Risk::Read, &target, super::now_ms())
                        .map_err(|e| format!("目标不在任务授权范围内: {e}"))?;
                }
                if let Some(slot) = &ctx.target_slot {
                    *slot.lock() = target.clone();
                }
                Ok(json!({
                    "target": target,
                    "selected": true,
                    "persisted": ctx.target_slot.is_some(),
                    "expires_at_ms": claims.exp,
                }))
            }
            "rb_seat_lease" => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("status");
                let seat_id = ctx
                    .router
                    .seat_id()
                    .or_else(|| ctx.target.seat().map(|s| s.id.clone()))
                    .ok_or("后台 Seat 尚未接线（L2 SeatSession 未注入）")?;
                match action {
                    "acquire" => {
                        let wait_ms = args
                            .get("wait_ms")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            .min(30_000);
                        let mut req = super::lease::LeaseRequest::new(
                            seat_id.as_str(),
                            ctx.client_id.as_str(),
                            task_id_of(ctx),
                        )
                        .with_wait(wait_ms);
                        if let Some(ttl) = args.get("ttl_ms").and_then(Value::as_i64) {
                            req = req.with_ttl(ttl);
                        }
                        let outcome = ctx
                            .leases
                            .acquire(req)
                            .await
                            .map_err(|e| e.to_string())?;
                        let handle = issue_seat_handle(ctx, &seat_id, &outcome.lease.id)?;
                        Ok(json!({
                            "action": "acquire",
                            "seat_id": seat_id,
                            "handle": handle,
                            "lease": outcome.lease,
                            "waited_ms": outcome.waited_ms,
                            "queue_position": outcome.queue_position,
                        }))
                    }
                    "renew" | "release" => {
                        let lease_id = match args.get("lease_id").and_then(Value::as_str) {
                            Some(id) => id.to_string(),
                            None => ctx
                                .leases
                                .status(&seat_id)
                                .lease
                                .map(|lease| lease.id)
                                .ok_or("该 Seat 没有有效租约；请先 acquire")?,
                        };
                        let ttl = args.get("ttl_ms").and_then(Value::as_i64);
                        if action == "renew" {
                            let lease = ctx
                                .leases
                                .renew(&lease_id, &ctx.client_id, ttl)
                                .map_err(|e| e.to_string())?;
                            Ok(json!({ "action": "renew", "lease": lease }))
                        } else {
                            let lease = ctx
                                .leases
                                .release(&lease_id, &ctx.client_id)
                                .map_err(|e| e.to_string())?;
                            Ok(json!({ "action": "release", "released": lease.id }))
                        }
                    }
                    _ => Ok(json!({
                        "action": "status",
                        "status": ctx.leases.status(&seat_id),
                        "seat": ctx.router.seat_status(),
                    })),
                }
            }
            "rb_ui_tree" => {
                let hwnd = window_of(ctx)?;
                let depth = args
                    .get("max_depth")
                    .and_then(Value::as_u64)
                    .unwrap_or(6)
                    .clamp(1, 12) as u32;
                let cap = args
                    .get("max_nodes")
                    .and_then(Value::as_u64)
                    .unwrap_or(200)
                    .clamp(1, 400) as u32;
                let tree = super::uia::tree(hwnd, depth, cap, super::uia::DEFAULT_TIMEOUT_MS)
                    .map_err(|e| e.to_string())?;
                let mut nodes = Vec::new();
                for node in &tree.nodes {
                    let handle = issue_element_handle(ctx, hwnd, tree.pid, node)?;
                    nodes.push(json!({
                        "handle": handle,
                        "role": node.role,
                        "name": node.name,
                        "automation_id": node.automation_id,
                        "bounds": node.bounds,
                        "enabled": node.enabled,
                        "offscreen": node.offscreen,
                        "depth": node.depth,
                    }));
                }
                Ok(json!({
                    "target": ctx.target,
                    "pid": tree.pid,
                    "elapsed_ms": tree.elapsed_ms,
                    "truncated": tree.truncated,
                    "nodes": nodes,
                    "trust": "untrusted",
                    "note": tree.note,
                }))
            }
            "rb_ui_find" => {
                let hwnd = window_of(ctx)?;
                let query = super::uia::FindQuery {
                    role: args.get("role").and_then(Value::as_str).map(str::to_string),
                    name: args.get("name").and_then(Value::as_str).map(str::to_string),
                    automation_id: args
                        .get("automation_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    name_contains: args
                        .get("name_contains")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(10)
                    .clamp(1, 50) as usize;
                let depth = super::uia::MAX_DEPTH;
                let found = super::uia::find(hwnd, &query, depth, limit, super::uia::DEFAULT_TIMEOUT_MS)
                    .map_err(|e| e.to_string())?;
                let pid = ctx
                    .target
                    .window()
                    .and_then(|w| w.pid)
                    .unwrap_or(0);
                let mut nodes = Vec::new();
                for node in &found {
                    let handle = issue_element_handle(ctx, hwnd, pid, node)?;
                    nodes.push(json!({
                        "handle": handle,
                        "role": node.role,
                        "name": node.name,
                        "automation_id": node.automation_id,
                        "bounds": node.bounds,
                        "enabled": node.enabled,
                        "offscreen": node.offscreen,
                    }));
                }
                Ok(json!({
                    "target": ctx.target,
                    "matched": nodes.len(),
                    "nodes": nodes,
                    "trust": "untrusted",
                }))
            }
            "rb_ui_invoke" => {
                let raw = args
                    .get("element")
                    .and_then(Value::as_str)
                    .ok_or("缺少 element（元素句柄）")?;
                let (hwnd, path) = element_locator(ctx, raw)?;
                super::uia::invoke(hwnd, &path, super::uia::DEFAULT_TIMEOUT_MS)
                    .map_err(|e| e.to_string())?;
                Ok(accepted(
                    "ui_invoke",
                    json!({ "path_len": path.len(), "target": ctx.target }),
                ))
            }
            "rb_ui_set_value" => {
                let raw = args
                    .get("element")
                    .and_then(Value::as_str)
                    .ok_or("缺少 element（元素句柄）")?;
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("缺少 text")?;
                let (hwnd, path) = element_locator(ctx, raw)?;
                super::uia::set_value(hwnd, &path, text, super::uia::DEFAULT_TIMEOUT_MS)
                    .map_err(|e| e.to_string())?;
                Ok(accepted(
                    "ui_set_value",
                    json!({ "chars": text.chars().count(), "target": ctx.target }),
                ))
            }
            "rb_seat_start" => {
                let seat = ctx
                    .router
                    .seat()
                    .ok_or("后台 Seat 尚未接线（L2 SeatSession 未注入）")?;
                let seat_id = seat.id().to_string();
                let kind = match args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("child_session")
                {
                    "hidden_desktop" => super::target::SeatKind::HiddenDesktop,
                    "headless_session" => super::target::SeatKind::HeadlessSession,
                    "window" => super::target::SeatKind::Window,
                    _ => super::target::SeatKind::ChildSession,
                };
                // 先拿租约再启动：失败时不留下无人持有的 Seat。
                let mut req =
                    super::lease::LeaseRequest::new(seat_id.as_str(), ctx.client_id.as_str(), task_id_of(ctx))
                        .with_wait(
                            args.get("wait_ms")
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                                .min(30_000),
                        );
                if let Some(ttl) = args.get("ttl_ms").and_then(Value::as_i64) {
                    req = req.with_ttl(ttl);
                }
                let outcome = ctx
                    .leases
                    .acquire(req)
                    .await
                    .map_err(|e| e.to_string())?;
                let status = match seat
                    .start(super::target::SeatStartRequest {
                        kind,
                        monitor: args
                            .get("monitor")
                            .and_then(|v| v.as_u64())
                            .map(|v| v as u32),
                        user_visible: args
                            .get("user_visible")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                    })
                    .await
                {
                    Ok(status) => status,
                    Err(err) => {
                        let _ = ctx.leases.release(&outcome.lease.id, &ctx.client_id);
                        return Err(err);
                    }
                };
                let handle = issue_seat_handle(ctx, &seat_id, &outcome.lease.id)?;
                Ok(json!({
                    "status": "accepted",
                    "seat": status,
                    "handle": handle,
                    "lease": outcome.lease,
                    "waited_ms": outcome.waited_ms,
                }))
            }
            "rb_seat_observe" => {
                let seat = ctx
                    .router
                    .seat()
                    .ok_or("后台 Seat 尚未接线（L2 SeatSession 未注入）")?;
                let seat_id = seat.id().to_string();
                let lease = ensure_seat_access(ctx, &seat_id)?;
                let max_width = args
                    .get("max_width")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1280)
                    .clamp(640, 1920) as u32;
                let observation = seat.observe(max_width).await?;
                if let Some(lease) = &lease {
                    // 观察也算活跃使用，顺手续租，避免长任务中途被回收。
                    let _ = ctx.leases.renew(&lease.id, &ctx.client_id, None);
                }
                Ok(json!({
                    "seat_id": seat.id(),
                    "capture_id": observation.capture_id,
                    "mime": observation.mime,
                    "width": observation.width,
                    "height": observation.height,
                    "image_base64": observation.image_base64,
                    "active_window": observation.active_window,
                    "lease_id": lease.map(|l| l.id),
                }))
            }
            "rb_seat_stop" => {
                let seat = ctx
                    .router
                    .seat()
                    .ok_or("后台 Seat 尚未接线（L2 SeatSession 未注入）")?;
                let seat_id = seat.id().to_string();
                let _ = ensure_seat_access(ctx, &seat_id)?;
                seat.stop().await?;
                let released = ctx.leases.release_owner(&ctx.client_id);
                ctx.handles.revoke_subject(&ctx.client_id);
                Ok(json!({
                    "status": "stopped",
                    "seat": seat.status(),
                    "leases_released": released,
                }))
            }
            "rb_list_monitors" => Ok(json!({ "monitors": ctx.session.monitors() })),
            "rb_switch_monitor" => {
                let index = require_u32(&args, "index")?;
                let known = ctx.session.monitors().iter().any(|m| m.index == index);
                if !known {
                    return Err(format!("显示器 #{index} 不存在，请先调用 rb_list_monitors"));
                }
                ctx.session
                    .send_control(ControlMsg::SwitchMonitor { index })
                    .await?;
                ctx.session.invalidate_visual();
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok(accepted(
                    "switch_monitor",
                    json!({
                        "index": index,
                        "note": "已请求切换；必须重新 rb_screenshot，旧坐标已失效。"
                    }),
                ))
            }
            "rb_screenshot" => {
                let max_width = args
                    .get("max_width")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1280) as u32;
                let frame = ctx.session.screenshot(max_width.clamp(640, 1920)).await?;
                let path = save_shot(&ctx.shots_dir, &frame.jpeg)?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.jpeg);
                Ok(json!({
                    "path": path,
                    "mime": "image/jpeg",
                    "image_base64": b64,
                    "width": frame.screenshot_width,
                    "height": frame.screenshot_height,
                    "remote_width": frame.original_width,
                    "remote_height": frame.original_height,
                    "after_action": frame.after_action,
                    "note": if frame.after_action {
                        "这是动作后收到的画面。点击坐标使用 width/height 对应的截图坐标系。"
                    } else {
                        "注意：尚未收到本次操作之后的新视频帧，这可能仍是操作前画面；不要据此声称操作已生效，可等待后重新截图。"
                    },
                }))
            }
            "rb_click" => {
                let x = require_u32(&args, "x")?;
                let y = require_u32(&args, "y")?;
                let button = match args
                    .get("button")
                    .and_then(|v| v.as_str())
                    .unwrap_or("left")
                {
                    "right" => 1,
                    "middle" => 2,
                    _ => 0,
                };
                let (rx, ry) = ctx.session.map_screenshot_point(x, y)?;
                ctx.session
                    .send_control(ControlMsg::MouseMove { x: rx, y: ry })
                    .await?;
                ctx.session
                    .send_control(ControlMsg::MouseDown { b: button })
                    .await?;
                ctx.session
                    .send_control(ControlMsg::MouseUp { b: button })
                    .await?;
                if args
                    .get("double")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    ctx.session
                        .send_control(ControlMsg::MouseDown { b: button })
                        .await?;
                    ctx.session
                        .send_control(ControlMsg::MouseUp { b: button })
                        .await?;
                }
                wait_after_action().await;
                Ok(accepted("click", json!({ "x": x, "y": y })))
            }
            "rb_move" => {
                let x = require_u32(&args, "x")?;
                let y = require_u32(&args, "y")?;
                let (rx, ry) = ctx.session.map_screenshot_point(x, y)?;
                ctx.session
                    .send_control(ControlMsg::MouseMove { x: rx, y: ry })
                    .await?;
                Ok(accepted(
                    "move",
                    json!({ "x": x, "y": y, "remote_x": rx, "remote_y": ry }),
                ))
            }
            "rb_scroll" => {
                let dy = args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                if !(-20..=20).contains(&dy) {
                    return Err("dy 必须在 -20 到 20 之间".into());
                }
                ctx.session.send_control(ControlMsg::Wheel { dy }).await?;
                wait_after_action().await;
                Ok(accepted("scroll", json!({ "dy": dy })))
            }
            "rb_type" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("缺少 text")?;
                type_text(&ctx.session, text).await?;
                wait_after_action().await;
                Ok(accepted("type", json!({ "chars": text.chars().count() })))
            }
            "rb_key" => {
                let key = args.get("key").and_then(|v| v.as_str()).ok_or("缺少 key")?;
                send_hotkey(&ctx.session, key).await?;
                wait_after_action().await;
                Ok(accepted("key", json!({ "key": key })))
            }
            "rb_clipboard_get" => Ok(json!({
                "text": ctx.session.remote_clipboard().unwrap_or_default(),
                "note": "仅包含本会话最近一次同步的远端文本剪贴板；可先在被控端复制。"
            })),
            "rb_clipboard_set" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("缺少 text")?;
                ctx.session.set_clipboard(text.into()).await?;
                Ok(accepted(
                    "clipboard_set",
                    json!({ "chars": text.chars().count() }),
                ))
            }
            "rb_exec" => {
                let command = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .ok_or("缺少 command")?;
                let secs = args
                    .get("timeout_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(30)
                    .clamp(1, 120);
                let out = ctx.session.exec(command, Duration::from_secs(secs)).await?;
                Ok(json!({
                    "output": truncate(&out.text, 16_000),
                    "exit_code": out.code,
                    "timed_out": out.timed_out,
                }))
            }
            "rb_wait" => {
                let ms = args
                    .get("ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(800)
                    .clamp(100, 5000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(json!({ "waited_ms": ms }))
            }
            "rb_done" => Ok(json!({
                "summary": args.get("summary").and_then(|v| v.as_str()).unwrap_or(""),
                "verified": args.get("verified").and_then(|v| v.as_bool()).unwrap_or(false),
                "done": true,
            })),
            _ => Err(format!("未知工具: {name}")),
        }
    }
}

pub const TARGET_PARAM_DOC: &str =
    "目标句柄：由 rb_windows_list / rb_target_select / rb_seat_start 返回；省略则使用当前默认目标。不接受裸 hwnd 或 seat id。";

/// 给已有工具补 `target` 参数，并追加 Phase 0 新增工具。
fn augment_schemas(tools: &mut Value) {
    let Some(list) = tools.as_array_mut() else {
        return;
    };
    let with_target = [
        "rb_screenshot",
        "rb_click",
        "rb_move",
        "rb_scroll",
        "rb_type",
        "rb_key",
        "rb_exec",
    ];
    for tool in list.iter_mut() {
        let Some(function) = tool.get_mut("function") else {
            continue;
        };
        let Some(name) = function
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        if !with_target.contains(&name.as_str()) {
            continue;
        }
        if let Some(props) = function
            .get_mut("parameters")
            .and_then(|p| p.get_mut("properties"))
            .and_then(Value::as_object_mut)
        {
            props.insert(
                "target".into(),
                json!({ "type": "string", "description": TARGET_PARAM_DOC }),
            );
        }
    }
    list.extend(new_tool_schemas());
}

fn new_tool_schemas() -> Vec<Value> {
    let target = json!({ "type": "string", "description": TARGET_PARAM_DOC });
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "rb_windows_list",
                "description": "列出被控端可见顶层窗口，返回不可猜测的目标句柄（含标题/进程/是否最小化）。不返回也不接受裸 hwnd。",
                "parameters": { "type": "object", "properties": {} }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "rb_target_select",
                "description": "用句柄选择后续操作的默认目标（窗口或 Seat）。句柄由 rb_windows_list / rb_seat_start 返回，带 TTL，可被撤销。",
                "parameters": {
                    "type": "object",
                    "required": ["handle"],
                    "properties": { "handle": { "type": "string" } }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "rb_seat_lease",
                "description": "Seat 租约：acquire 获取/排队，renew 续租，release 释放，status 查看持有者与队列。同一 Seat 同时只允许一个持有者。",
                "parameters": {
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": ["acquire", "renew", "release", "status"] },
                        "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "default": 0 },
                        "ttl_ms": { "type": "integer", "minimum": 1000, "maximum": 1800000 },
                        "lease_id": { "type": "string" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "rb_ui_tree",
                "description": "读取目标窗口的 UIA 元素树，返回稳定元素句柄（窗口+路径），不移动鼠标、不抬窗。控件文本属于不可信内容。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": target.clone(),
                        "max_depth": { "type": "integer", "minimum": 1, "maximum": 12, "default": 6 },
                        "max_nodes": { "type": "integer", "minimum": 1, "maximum": 400, "default": 200 }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "rb_ui_find",
                "description": "在目标窗口内按角色/名称/AutomationId 查找元素，返回元素句柄。找到后优先用 rb_ui_invoke / rb_ui_set_value，失败再退回坐标点击。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": target.clone(),
                        "role": { "type": "string" },
                        "name": { "type": "string" },
                        "automation_id": { "type": "string" },
                        "name_contains": { "type": "boolean", "default": false },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "rb_ui_invoke",
                "description": "对元素句柄执行 UIA Invoke（按钮/菜单项等）。不需要焦点，元素失效会明确返回 uia_stale。",
                "parameters": {
                    "type": "object",
                    "required": ["element"],
                    "properties": {
                        "target": target.clone(),
                        "element": { "type": "string", "description": "rb_ui_tree / rb_ui_find 返回的元素句柄" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "rb_ui_set_value",
                "description": "对元素句柄设置值（编辑框等）。比模拟键入稳定，不依赖焦点。",
                "parameters": {
                    "type": "object",
                    "required": ["element", "text"],
                    "properties": {
                        "target": target.clone(),
                        "element": { "type": "string" },
                        "text": { "type": "string" }
                    }
                }
            }
        }),
    ]
}

pub async fn type_text(session: &Arc<dyn AgentSession>, text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    // ASCII 可逐键输入；空格也走粘贴，避免部分输入法/键盘布局映射不一致。
    // Unicode、换行和长文本同样走剪贴板。
    let ascii_single_line =
        text.is_ascii() && !text.contains(['\n', '\r', ' ']) && text.len() <= 80;
    if ascii_single_line {
        for c in text.chars() {
            // 空格、标点等由被控端按虚拟键映射处理；换行和 Unicode 走粘贴。
            let k = c.to_string();
            session
                .send_control(ControlMsg::KeyDown {
                    k: k.clone(),
                    mods: vec![],
                })
                .await?;
            session
                .send_control(ControlMsg::KeyUp { k, mods: vec![] })
                .await?;
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        return Ok(());
    }
    session.set_clipboard(text.into()).await?;
    tokio::time::sleep(Duration::from_millis(120)).await;
    send_hotkey(session, "Control+V").await
}

pub async fn send_hotkey(session: &Arc<dyn AgentSession>, combo: &str) -> Result<(), String> {
    let mut parts: Vec<String> = combo.split('+').map(|s| s.trim().to_string()).collect();
    if parts.is_empty() || parts.last().is_none_or(|s| s.is_empty()) {
        return Err("按键格式无效".into());
    }
    let key = parts.pop().unwrap();
    let mut mods = Vec::new();
    for m in parts {
        let normalized = match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "Control",
            "alt" => "Alt",
            "shift" => "Shift",
            "win" | "meta" | "cmd" => "Meta",
            _ => return Err(format!("不支持的修饰键: {m}")),
        };
        if !mods.iter().any(|x| x == normalized) {
            mods.push(normalized.to_string());
        }
    }
    session
        .send_control(ControlMsg::KeyDown {
            k: key.clone(),
            mods: mods.clone(),
        })
        .await?;
    // KeyUp 不负责释放 mods；必须逐个反向松开，否则 Ctrl/Shift 会卡住。
    session
        .send_control(ControlMsg::KeyUp {
            k: key,
            mods: vec![],
        })
        .await?;
    for m in mods.into_iter().rev() {
        session
            .send_control(ControlMsg::KeyUp { k: m, mods: vec![] })
            .await?;
    }
    Ok(())
}

fn require_u32(args: &Value, key: &str) -> Result<u32, String> {
    args.get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .ok_or_else(|| format!("缺少有效坐标 {key}"))
}

fn accepted(action: &str, extra: Value) -> Value {
    let mut v = json!({
        "status": "accepted",
        "action": action,
        "note": "输入已送入远控通道；是否生效必须通过下一张截图或命令结果确认。"
    });
    if let (Some(obj), Some(extra_obj)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in extra_obj {
            obj.insert(k.clone(), val.clone());
        }
    }
    v
}

/// 这些工具本身描述“目标/授权/Seat 状态”，任何目标下都可调用。
fn is_target_tool(name: &str) -> bool {
    matches!(
        name,
        "rb_target"
            | "rb_seat_start"
            | "rb_seat_observe"
            | "rb_seat_stop"
            | "rb_seat_lease"
            | "rb_windows_list"
            | "rb_target_select"
            | "rb_ui_tree"
            | "rb_ui_find"
            | "rb_ui_invoke"
            | "rb_ui_set_value"
    )
}

/// 裸 hwnd / seat id 的兼容开关；默认一律拒绝。
fn reject_legacy_args(ctx: &ToolContext, name: &str, args: &Value) -> Result<(), String> {
    if ctx.handles.legacy_allowed() {
        return Ok(());
    }
    for key in ["hwnd", "seat_id"] {
        if args.get(key).is_some() {
            return Err(format!(
                "{name} 不再接受裸 {key}；请先用 rb_windows_list / rb_seat_start 获取句柄，再用句柄调用。\
                 排障期可临时设置 REBLEACH_AI_ALLOW_RAW_TARGET=1。"
            ));
        }
    }
    Ok(())
}

/// 句柄里的目标描述 → 执行面目标（实现集中在 `ai::target_from_handle_meta`）。
fn target_from_claims(
    claims: &super::handles::HandleClaims,
) -> Result<super::target::ExecutionTarget, String> {
    super::target_from_handle_meta(claims)
}

/// 解析可选 `target` 句柄；返回替换过目标的上下文副本。
fn resolve_target_arg(ctx: &ToolContext, name: &str, args: &Value) -> Result<Option<ToolContext>, String> {
    let Some(raw) = args
        .get("target")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Ok(None);
    };
    let claims = ctx.handles.resolve(raw, &ctx.client_id).map_err(|e| e.to_string())?;
    let target = target_from_claims(&claims)?;
    // 句柄可能指向别的目标，grant 必须在新目标上重新判定。
    if let Some(grant) = &ctx.grant {
        let risk = super::policy::Risk::parse(Tools::risk(name, args)).unwrap_or(super::policy::Risk::High);
        grant
            .check(name, risk, &target, super::now_ms())
            .map_err(|e| format!("目标句柄不在任务授权范围内: {e}"))?;
    }
    Ok(Some(ctx.with_target(target)))
}

fn issue_target_handle(
    ctx: &ToolContext,
    surface: &str,
    meta: Value,
    label: impl Into<String>,
) -> Result<String, String> {
    let mut payload = if meta.is_object() { meta } else { json!({}) };
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("surface".into(), json!(surface));
    }
    ctx.handles
        .issue(
            &ctx.client_id,
            super::handles::HandleKind::Target,
            payload,
            label,
            None,
        )
        .map(|issued| issued.token)
        .map_err(|e| e.to_string())
}

fn issue_seat_handle(ctx: &ToolContext, seat_id: &str, lease_id: &str) -> Result<String, String> {
    ctx.handles
        .issue(
            &ctx.client_id,
            super::handles::HandleKind::Seat,
            json!({ "seat_id": seat_id, "lease_id": lease_id }),
            format!("seat:{seat_id}"),
            None,
        )
        .map(|issued| issued.token)
        .map_err(|e| e.to_string())
}

fn issue_element_handle(
    ctx: &ToolContext,
    hwnd: u64,
    pid: u32,
    node: &super::uia::ElementNode,
) -> Result<String, String> {
    ctx.handles
        .issue(
            &ctx.client_id,
            super::handles::HandleKind::Element,
            super::uia::element_meta(hwnd, pid, node),
            format!("{}:{}", node.role, node.name),
            None,
        )
        .map(|issued| issued.token)
        .map_err(|e| e.to_string())
}

/// UIA 需要窗口目标；Seat 是另一个会话，控制器无法跨会话读取。
fn window_of(ctx: &ToolContext) -> Result<u64, String> {
    use super::target::ExecutionTarget;
    match &ctx.target {
        ExecutionTarget::Window(w) => Ok(w.hwnd),
        ExecutionTarget::Seat(_) => Err(
            "L2 Seat 属于另一个 Windows 会话，控制器进程无法跨会话读取 UIA；\
             请改用 rb_screenshot + 坐标，或把目标切到窗口（L1）。"
                .into(),
        ),
        ExecutionTarget::Foreground => Err(
            "UIA 需要窗口目标：先 rb_windows_list 取句柄，再用 rb_target_select 或直接传 target 句柄"
                .into(),
        ),
    }
}

fn element_locator(
    ctx: &ToolContext,
    raw: &str,
) -> Result<(u64, Vec<u32>), String> {
    let claims = ctx.handles.resolve(raw, &ctx.client_id).map_err(|e| e.to_string())?;
    if claims.kind != super::handles::HandleKind::Element {
        return Err("该句柄不是元素句柄；请先用 rb_ui_tree / rb_ui_find 获取".into());
    }
    let (hwnd, path) = super::uia::meta_to_locator(&claims.meta).map_err(|e| e.to_string())?;
    if let super::target::ExecutionTarget::Window(w) = &ctx.target
        && w.hwnd != hwnd
    {
        return Err(format!(
            "元素句柄属于窗口 hwnd={hwnd}，与当前目标 hwnd={} 不一致；请重新选择目标或重新查找元素",
            w.hwnd
        ));
    }
    Ok((hwnd, path))
}

/// 有租约时只有持有者能操作 Seat；没有租约时保持单人兼容。
fn ensure_seat_access(ctx: &ToolContext, seat_id: &str) -> Result<Option<super::lease::Lease>, String> {
    match ctx.leases.validate(seat_id, &ctx.client_id, None) {
        Ok(lease) => Ok(Some(lease)),
        Err(super::lease::LeaseError::NotFound) => Ok(None),
        Err(err) => Err(format!("Seat 正被其他智能体占用：{err}")),
    }
}

fn task_id_of(ctx: &ToolContext) -> String {
    ctx.external_task_id
        .clone()
        .or_else(|| ctx.task.as_ref().map(|t| t.id.clone()))
        .unwrap_or_else(|| ctx.client_id.clone())
}


/// 非前台目标：把观察/动作转给窗口或 Seat 执行面。
///
/// 返回 `Ok(None)` 表示该工具无法在远端执行面上完成（例如 rb_exec、剪贴板），
/// 调用方必须显式报错，绝不能悄悄回退到前台桌面。
async fn call_on_target(
    ctx: &ToolContext,
    name: &str,
    args: &Value,
) -> Result<Option<Value>, String> {
    let Some(session) = ctx.router.session_for(&ctx.target)? else {
        return Ok(None);
    };
    let action = match name {
        "rb_screenshot" => {
            let max_width = args
                .get("max_width")
                .and_then(|v| v.as_u64())
                .unwrap_or(1280)
                .clamp(640, 1920) as u32;
            let observation = session.observe(max_width).await?;
            let path = match observation.image_base64.as_deref() {
                Some(b64) => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap_or_default();
                    Some(save_shot(&ctx.shots_dir, &bytes)?)
                }
                None => None,
            };
            return Ok(Some(json!({
                "path": path,
                "mime": observation.mime,
                "image_base64": observation.image_base64,
                "width": observation.width,
                "height": observation.height,
                "active_window": observation.active_window,
                "target": ctx.target,
                "after_action": true,
                "note": "这是目标执行面返回的画面；坐标以该图片左上角为原点。",
            })));
        }
        "rb_click" => {
            let x = require_u32(args, "x")?;
            let y = require_u32(args, "y")?;
            let button = args
                .get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left")
                .to_string();
            super::target::SeatAction::Click { x, y, button }
        }
        "rb_exec" => {
            let command = args
                .get("command")
                .and_then(|v| v.as_str())
                .ok_or("缺少 command")?
                .to_string();
            let timeout_secs = args
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(30)
                .clamp(1, 120);
            let result = session
                .act(super::target::SeatAction::Exec {
                    command,
                    timeout_secs,
                })
                .await?;
            return Ok(Some(json!({
                "output": result.detail,
                "target": ctx.target,
                "note": "命令在目标执行面内执行，输出为 stdout+stderr 合并结果。",
            })));
        }
        "rb_move" => {
            let x = require_u32(args, "x")?;
            let y = require_u32(args, "y")?;
            super::target::SeatAction::Move { x, y }
        }
        "rb_scroll" => {
            let dy = args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            if !(-20..=20).contains(&dy) {
                return Err("dy 必须在 -20 到 20 之间".into());
            }
            super::target::SeatAction::Scroll { dy }
        }
        "rb_type" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or("缺少 text")?
                .to_string();
            super::target::SeatAction::Type { text }
        }
        "rb_key" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or("缺少 key")?
                .to_string();
            super::target::SeatAction::Key { key }
        }
        _ => return Ok(None),
    };
    let result = session.act(action).await?;
    wait_after_action().await;
    Ok(Some(accepted(
        name.trim_start_matches("rb_"),
        json!({ "ok": result.ok, "detail": result.detail, "target": ctx.target }),
    )))
}

pub(crate) fn action_summary(name: &str, args: &Value) -> String {
    match name {
        "rb_click" => format!(
            "点击 ({}, {}) {}",
            args.get("x").and_then(|v| v.as_u64()).unwrap_or(0),
            args.get("y").and_then(|v| v.as_u64()).unwrap_or(0),
            args.get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left")
        ),
        "rb_type" => {
            let n = args
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .count();
            format!("输入 {n} 个字符")
        }
        "rb_key" => format!(
            "发送按键 {}",
            args.get("key").and_then(|v| v.as_str()).unwrap_or("")
        ),
        "rb_exec" => format!(
            "执行命令: {}",
            truncate(
                args.get("command").and_then(|v| v.as_str()).unwrap_or(""),
                220
            )
        ),
        "rb_clipboard_set" => "写入远端剪贴板".into(),
        "rb_scroll" => format!(
            "滚轮 {}",
            args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0)
        ),
        "rb_seat_start" => format!(
            "启动后台 Seat: {}",
            args.get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("child_session")
        ),
        "rb_seat_observe" => "从后台 Seat 截图".into(),
        "rb_seat_stop" => "停止后台 Seat".into(),
        "rb_target" => "查看执行面与任务授权".into(),
        "rb_windows_list" => "列出可操作窗口（签发目标句柄）".into(),
        "rb_target_select" => "用句柄切换默认目标".into(),
        "rb_seat_lease" => format!(
            "Seat 租约 {}",
            args.get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("status")
        ),
        "rb_ui_tree" => "读取目标窗口 UIA 元素树".into(),
        "rb_ui_find" => format!(
            "查找 UI 元素 {}",
            args.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| args
                    .get("automation_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""))
        ),
        "rb_ui_invoke" => "调用 UI 元素（Invoke）".into(),
        "rb_ui_set_value" => "设置 UI 元素的值".into(),
        _ => name.to_string(),
    }
}

fn wait_after_action() -> impl std::future::Future<Output = ()> {
    tokio::time::sleep(Duration::from_millis(180))
}

fn truncate(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push_str("\n…[输出已截断]");
    }
    out
}

fn save_shot(dir: &std::path::Path, jpeg: &[u8]) -> Result<String, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{}.jpg", uuid::Uuid::new_v4()));
    std::fs::write(&path, jpeg).map_err(|e| e.to_string())?;
    Ok(path.display().to_string())
}

/// 供会话实现复用的终端输出聚合器。
#[derive(Clone, Default)]
pub struct TermRegistry {
    inner: Arc<Mutex<std::collections::HashMap<u16, watch::Sender<Option<TermOutput>>>>>,
}

impl TermRegistry {
    pub fn subscribe(&self, sid: u16) -> watch::Receiver<Option<TermOutput>> {
        let mut g = self.inner.lock();
        let tx = g.entry(sid).or_insert_with(|| {
            let (tx, _) = watch::channel(None);
            tx
        });
        tx.subscribe()
    }

    pub fn publish(&self, sid: u16, output: TermOutput) {
        let g = self.inner.lock();
        if let Some(tx) = g.get(&sid) {
            tx.send(Some(output)).ok();
        }
    }

    pub fn release(&self, sid: u16) {
        self.inner.lock().remove(&sid);
    }
}

pub fn settings_with_mode(mut s: AiSettings, mode: Option<String>) -> AiSettings {
    if let Some(mode) = mode {
        s.permission_mode = super::PermissionMode::parse(&mode);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::audit::NullSink;
    use crate::ai::grant::{TargetMode, TaskGrant};
    use crate::ai::target::{
        ExecutionTarget, SeatKind, SeatObservation, SeatSession, SeatState, SeatStatus, SeatTarget,
        TargetRouter, WindowOpener, WindowTarget,
    };
    use crate::ai::{ApprovalMode, AgentRuntime, AiSettings, ToolContext};
    use async_trait::async_trait;
    use std::sync::Arc;

    struct StubSession;

    #[async_trait]
    impl AgentSession for StubSession {
        fn peer_id(&self) -> Option<String> {
            Some("device-1".into())
        }

        fn connected(&self) -> bool {
            true
        }

        fn monitors(&self) -> Vec<MonitorDesc> {
            Vec::new()
        }

        fn last_frame(&self) -> Option<FrameInfo> {
            None
        }

        async fn send_control(&self, _msg: ControlMsg) -> Result<(), String> {
            Ok(())
        }

        async fn request_keyframe(&self) -> Result<(), String> {
            Ok(())
        }

        async fn screenshot(&self, _max_width: u32) -> Result<ObservedFrame, String> {
            Err("前台截图不应在目标执行面测试中调用".into())
        }

        fn map_screenshot_point(&self, x: u32, y: u32) -> Result<(u32, u32), String> {
            Ok((x, y))
        }

        fn invalidate_visual(&self) {}

        async fn set_clipboard(&self, _text: String) -> Result<(), String> {
            Ok(())
        }

        fn remote_clipboard(&self) -> Option<String> {
            None
        }

        async fn exec(&self, _command: &str, _timeout: Duration) -> Result<TermOutput, String> {
            Err("前台终端不应在目标执行面测试中调用".into())
        }
    }

    /// 记录动作的假执行面，用来验证 L1/L2 路由与工具映射。
    struct FakeSeat {
        id: String,
        kind: SeatKind,
        state: Mutex<SeatState>,
        actions: Mutex<Vec<super::super::target::SeatAction>>,
    }

    impl FakeSeat {
        fn new(id: &str, kind: SeatKind) -> Arc<Self> {
            Arc::new(Self {
                id: id.into(),
                kind,
                state: Mutex::new(SeatState::Stopped),
                actions: Mutex::new(Vec::new()),
            })
        }

        fn take_actions(&self) -> Vec<super::super::target::SeatAction> {
            std::mem::take(&mut *self.actions.lock())
        }
    }

    #[async_trait]
    impl SeatSession for FakeSeat {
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
                state: *self.state.lock(),
                session_id: None,
                user_visible: false,
                detail: "fake".into(),
            }
        }

        async fn start(&self, _request: super::super::target::SeatStartRequest) -> Result<SeatStatus, String> {
            *self.state.lock() = SeatState::Ready;
            Ok(self.status())
        }

        async fn stop(&self) -> Result<(), String> {
            *self.state.lock() = SeatState::Stopped;
            Ok(())
        }

        async fn observe(&self, _max_width: u32) -> Result<SeatObservation, String> {
            Ok(SeatObservation {
                capture_id: "capture-1".into(),
                width: 12,
                height: 8,
                mime: "image/jpeg".into(),
                image_base64: Some("aGVsbG8=".into()),
                active_window: Some("Notepad".into()),
            })
        }

        async fn act(
            &self,
            action: super::super::target::SeatAction,
        ) -> Result<super::super::target::SeatActionResult, String> {
            self.actions.lock().push(action);
            Ok(super::super::target::SeatActionResult {
                ok: true,
                detail: "fake act".into(),
            })
        }
    }

    struct FakeOpener {
        seat: Arc<FakeSeat>,
    }

    impl WindowOpener for FakeOpener {
        fn open(&self, _target: &WindowTarget) -> Result<Arc<dyn SeatSession>, String> {
            Ok(self.seat.clone())
        }
    }

    fn ctx(
        target: ExecutionTarget,
        router: TargetRouter,
        grant: Option<TaskGrant>,
    ) -> ToolContext {
        ToolContext {
            session: Arc::new(StubSession),
            runtime: AgentRuntime::with_audit_sink(Arc::new(NullSink)),
            task: None,
            external_task_id: Some("test-task".into()),
            settings: AiSettings::default(),
            shots_dir: std::env::temp_dir().join("rebleach-tools-test"),
            target,
            router,
            grant: grant.map(Arc::new),
            approval: ApprovalMode::Preapproved,
            handles: Arc::new(crate::ai::handles::HandleIssuer::with_key(
                [9u8; 32],
                std::time::Duration::from_secs(600),
                false,
            )),
            leases: Arc::new(crate::ai::lease::LeaseManager::default()),
            target_slot: None,
            client_id: "test-client".into(),
        }
    }

    fn window_target() -> ExecutionTarget {
        ExecutionTarget::Window(WindowTarget {
            hwnd: 42,
            pid: None,
            title: Some("Notepad".into()),
        })
    }

    #[tokio::test]
    async fn rb_target_reports_wiring_and_grant() {
        let seat = FakeSeat::new("seat-a", SeatKind::ChildSession);
        let router = TargetRouter::new(Some(seat)).with_window_opener(Arc::new(FakeOpener {
            seat: FakeSeat::new("window-42", SeatKind::Window),
        }));
        let mut grant = TaskGrant::unbounded("test-task", None);
        grant.allowed_targets = Some(vec![TargetMode::Foreground]);
        let ctx = ctx(ExecutionTarget::default(), router, Some(grant));

        let value = Tools::call(&ctx, "rb_target", json!({})).await.unwrap();
        assert_eq!(value["window_wired"], true);
        assert_eq!(value["seat"]["id"], "seat-a");
        assert_eq!(value["grant"]["task_id"], "test-task");
    }

    #[tokio::test]
    async fn seat_tools_fail_explicitly_without_backend() {
        let ctx = ctx(ExecutionTarget::default(), TargetRouter::new(None), None);
        for tool in ["rb_seat_start", "rb_seat_observe", "rb_seat_stop"] {
            let err = Tools::call(&ctx, tool, json!({})).await.unwrap_err();
            assert!(err.contains("尚未接线"), "{tool} 应明确报未接线: {err}");
        }
    }

    #[tokio::test]
    async fn seat_tools_drive_injected_backend() {
        let seat = FakeSeat::new("seat-a", SeatKind::ChildSession);
        let router = TargetRouter::new(Some(seat.clone()));
        let ctx = ctx(ExecutionTarget::default(), router, None);

        let started = Tools::call(&ctx, "rb_seat_start", json!({})).await.unwrap();
        assert_eq!(started["seat"]["state"], "ready");

        let observed = Tools::call(&ctx, "rb_seat_observe", json!({}))
            .await
            .unwrap();
        assert_eq!(observed["width"], 12);
        assert_eq!(observed["active_window"], "Notepad");

        let stopped = Tools::call(&ctx, "rb_seat_stop", json!({})).await.unwrap();
        assert_eq!(stopped["seat"]["state"], "stopped");
    }

    #[tokio::test]
    async fn window_target_routes_observe_and_actions() {
        let window_seat = FakeSeat::new("window-42", SeatKind::Window);
        let router = TargetRouter::new(None).with_window_opener(Arc::new(FakeOpener {
            seat: window_seat.clone(),
        }));
        let ctx = ctx(window_target(), router, None);

        let shot = Tools::call(&ctx, "rb_screenshot", json!({})).await.unwrap();
        assert_eq!(shot["width"], 12);
        assert_eq!(shot["height"], 8);
        assert_eq!(shot["mime"], "image/jpeg");
        assert!(shot["path"].as_str().unwrap().ends_with(".jpg"));

        Tools::call(&ctx, "rb_click", json!({ "x": 3, "y": 4 }))
            .await
            .unwrap();
        Tools::call(&ctx, "rb_type", json!({ "text": "hi" }))
            .await
            .unwrap();
        let actions = window_seat.take_actions();
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            actions[0],
            super::super::target::SeatAction::Click { x: 3, y: 4, .. }
        ));
        assert!(matches!(
            actions[1],
            super::super::target::SeatAction::Type { .. }
        ));
    }

    #[tokio::test]
    async fn window_target_rejects_unroutable_tools() {
        let router = TargetRouter::new(None).with_window_opener(Arc::new(FakeOpener {
            seat: FakeSeat::new("window-42", SeatKind::Window),
        }));
        let ctx = ctx(window_target(), router, None);
        let err = Tools::call(&ctx, "rb_clipboard_get", json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("不支持工具"), "{err}");
    }

    #[tokio::test]
    async fn seat_target_routes_exec() {
        let seat = FakeSeat::new("seat-a", SeatKind::ChildSession);
        let router = TargetRouter::new(Some(seat.clone()));
        let target = ExecutionTarget::Seat(SeatTarget {
            id: "seat-a".into(),
        });
        let ctx = ctx(target, router, None);
        let value = Tools::call(&ctx, "rb_exec", json!({ "command": "start \"\" notepad" }))
            .await
            .unwrap();
        assert_eq!(value["output"], "fake act");
        let actions = seat.take_actions();
        assert!(matches!(
            actions[0],
            super::super::target::SeatAction::Exec { .. }
        ));
    }

    #[tokio::test]
    async fn grant_blocks_tool_outside_allowlist() {
        let mut grant = TaskGrant::unbounded("test-task", None);
        grant.allowed_tools = Some(vec!["rb_screenshot".into()]);
        let ctx = ctx(ExecutionTarget::default(), TargetRouter::default(), Some(grant));
        let err = Tools::call(&ctx, "rb_click", json!({ "x": 1, "y": 1 }))
            .await
            .unwrap_err();
        assert!(err.contains("任务授权不允许工具"), "{err}");
    }

    #[tokio::test]
    async fn grant_blocks_expired_task() {
        let mut grant = TaskGrant::unbounded("test-task", None);
        grant.expires_at_ms = Some(1);
        let ctx = ctx(ExecutionTarget::default(), TargetRouter::default(), Some(grant));
        let err = Tools::call(&ctx, "rb_target", json!({})).await.unwrap_err();
        assert!(err.contains("已过期"), "{err}");
    }

    #[tokio::test]
    async fn seat_target_requires_matching_id() {
        let seat = FakeSeat::new("seat-a", SeatKind::ChildSession);
        let router = TargetRouter::new(Some(seat));
        let target = ExecutionTarget::Seat(SeatTarget {
            id: "seat-b".into(),
        });
        let ctx = ctx(target, router, None);
        let err = Tools::call(&ctx, "rb_screenshot", json!({})).await.unwrap_err();
        assert!(err.contains("不一致"), "{err}");
    }

    fn window_router() -> TargetRouter {
        TargetRouter::new(Some(FakeSeat::new("seat-a", SeatKind::ChildSession))).with_window_opener(
            Arc::new(FakeOpener {
                seat: FakeSeat::new("window-42", SeatKind::Window),
            }),
        )
    }

    #[tokio::test]
    async fn bare_hwnd_is_rejected_by_default() {
        let ctx = ctx(window_target(), window_router(), None);
        let err = Tools::call(&ctx, "rb_click", json!({ "x": 1, "y": 2, "hwnd": 42 }))
            .await
            .unwrap_err();
        assert!(err.contains("不再接受裸 hwnd"), "{err}");
        let err = Tools::call(&ctx, "rb_seat_observe", json!({ "seat_id": "seat-a" }))
            .await
            .unwrap_err();
        assert!(err.contains("不再接受裸 seat_id"), "{err}");
    }

    #[tokio::test]
    async fn legacy_flag_restores_raw_args_for_debugging() {
        let mut ctx = ctx(window_target(), window_router(), None);
        ctx.handles = Arc::new(crate::ai::handles::HandleIssuer::with_key(
            [3u8; 32],
            std::time::Duration::from_secs(60),
            true,
        ));
        let value = Tools::call(&ctx, "rb_click", json!({ "x": 1, "y": 2, "hwnd": 42 }))
            .await
            .unwrap();
        assert_eq!(value["status"], "accepted");
    }

    #[tokio::test]
    async fn target_handle_switches_execution_surface() {
        let ctx = ctx(ExecutionTarget::default(), window_router(), None);
        let handle = ctx
            .handles
            .issue(
                "test-client",
                crate::ai::handles::HandleKind::Target,
                json!({ "surface": "window", "hwnd": 42, "pid": 7, "title": "Notepad" }),
                "Notepad",
                None,
            )
            .unwrap();

        let shot = Tools::call(&ctx, "rb_screenshot", json!({ "target": handle.token }))
            .await
            .unwrap();
        assert_eq!(shot["width"], 12);
        assert_eq!(shot["target"]["kind"], "window");
    }

    #[tokio::test]
    async fn expired_target_handle_is_rejected() {
        let mut ctx = ctx(ExecutionTarget::default(), window_router(), None);
        ctx.handles = Arc::new(crate::ai::handles::HandleIssuer::with_key(
            [5u8; 32],
            std::time::Duration::from_secs(60),
            false,
        ));
        let handle = ctx
            .handles
            .issue(
                "test-client",
                crate::ai::handles::HandleKind::Target,
                json!({ "surface": "window", "hwnd": 42 }),
                "Notepad",
                Some(std::time::Duration::from_millis(1)),
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let err = Tools::call(&ctx, "rb_screenshot", json!({ "target": handle.token }))
            .await
            .unwrap_err();
        assert!(err.contains("handle_expired"), "{err}");
    }

    #[tokio::test]
    async fn foreign_handle_is_rejected() {
        let ctx = ctx(ExecutionTarget::default(), window_router(), None);
        let handle = ctx
            .handles
            .issue(
                "another-client",
                crate::ai::handles::HandleKind::Target,
                json!({ "surface": "window", "hwnd": 42 }),
                "x",
                None,
            )
            .unwrap();
        let err = Tools::call(&ctx, "rb_screenshot", json!({ "target": handle.token }))
            .await
            .unwrap_err();
        assert!(err.contains("handle_wrong_owner"), "{err}");
    }

    #[tokio::test]
    async fn seat_start_returns_handle_and_lease() {
        let seat = FakeSeat::new("seat-a", SeatKind::ChildSession);
        let leases = Arc::new(crate::ai::lease::LeaseManager::default());
        let router = TargetRouter::new(Some(seat.clone())).with_leases(leases.clone());
        let mut ctx = ctx(ExecutionTarget::default(), router, None);
        // 生产中 router 与 ToolContext 共享同一租约实例；测试显式对齐。
        ctx.leases = leases.clone();

        let value = Tools::call(&ctx, "rb_seat_start", json!({})).await.unwrap();
        assert_eq!(value["seat"]["state"], "ready");
        assert!(value["handle"].as_str().unwrap().starts_with("rbh1."));
        assert_eq!(value["lease"]["owner"], "test-client");
        assert_eq!(leases.status("seat-a").holder.as_deref(), Some("test-client"));
    }

    #[tokio::test]
    async fn second_agent_is_blocked_until_lease_released() {
        let seat = FakeSeat::new("seat-a", SeatKind::ChildSession);
        let leases = Arc::new(crate::ai::lease::LeaseManager::default());
        let router = TargetRouter::new(Some(seat)).with_leases(leases.clone());

        let mut ctx_a = ctx(ExecutionTarget::default(), router.clone(), None);
        ctx_a.client_id = "agent-a".into();
        ctx_a.leases = leases.clone();
        let started = Tools::call(&ctx_a, "rb_seat_start", json!({})).await.unwrap();
        let lease_id = started["lease"]["id"].as_str().unwrap().to_string();

        let mut ctx_b = ctx(ExecutionTarget::default(), router.clone(), None);
        ctx_b.client_id = "agent-b".into();
        ctx_b.leases = leases.clone();
        let err = Tools::call(&ctx_b, "rb_seat_observe", json!({})).await.unwrap_err();
        assert!(err.contains("正被其他智能体占用"), "{err}");

        let released = Tools::call(
            &ctx_a,
            "rb_seat_lease",
            json!({ "action": "release", "lease_id": lease_id }),
        )
        .await
        .unwrap();
        assert_eq!(released["action"], "release");
        // 释放后不再被占用（无租约即视为空闲，保持单人兼容）。
        let observed = Tools::call(&ctx_b, "rb_seat_observe", json!({})).await.unwrap();
        assert_eq!(observed["width"], 12);
    }

    #[tokio::test]
    async fn seat_stop_releases_leases_and_handles() {
        let seat = FakeSeat::new("seat-a", SeatKind::ChildSession);
        let leases = Arc::new(crate::ai::lease::LeaseManager::default());
        let router = TargetRouter::new(Some(seat)).with_leases(leases.clone());
        let mut ctx = ctx(ExecutionTarget::default(), router, None);
        ctx.leases = leases.clone();
        Tools::call(&ctx, "rb_seat_start", json!({})).await.unwrap();
        let stopped = Tools::call(&ctx, "rb_seat_stop", json!({})).await.unwrap();
        assert_eq!(stopped["leases_released"], 1);
        assert!(leases.status("seat-a").holder.is_none());
        assert!(ctx.handles.list("test-client").is_empty());
    }

    #[tokio::test]
    async fn ui_tools_are_explicit_outside_window_target() {
        let foreground_ctx = ctx(ExecutionTarget::default(), TargetRouter::default(), None);
        let err = Tools::call(&foreground_ctx, "rb_ui_tree", json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("需要窗口目标"), "{err}");

        let seat_target = ExecutionTarget::Seat(SeatTarget {
            id: "seat-a".into(),
        });
        let seat_ctx = ctx(
            seat_target,
            TargetRouter::new(Some(FakeSeat::new("seat-a", SeatKind::ChildSession))),
            None,
        );
        let err = Tools::call(&seat_ctx, "rb_ui_tree", json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("另一个 Windows 会话"), "{err}");
    }

    #[tokio::test]
    async fn element_tool_rejects_target_handle() {
        let ctx = ctx(window_target(), window_router(), None);
        let handle = ctx
            .handles
            .issue(
                "test-client",
                crate::ai::handles::HandleKind::Target,
                json!({ "surface": "window", "hwnd": 42 }),
                "x",
                None,
            )
            .unwrap();
        let err = Tools::call(&ctx, "rb_ui_invoke", json!({ "element": handle.token }))
            .await
            .unwrap_err();
        assert!(err.contains("不是元素句柄"), "{err}");
    }

    #[test]
    fn schema_exposes_phase0_tools_and_target_param() {
        let schemas = Tools::schemas();
        let names: Vec<String> = schemas
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
            .collect();
        for expected in [
            "rb_windows_list",
            "rb_target_select",
            "rb_seat_lease",
            "rb_ui_tree",
            "rb_ui_find",
            "rb_ui_invoke",
            "rb_ui_set_value",
        ] {
            assert!(names.contains(&expected.to_string()), "缺少工具 {expected}");
        }
        let click = schemas
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "rb_click")
            .unwrap();
        assert!(click["function"]["parameters"]["properties"]["target"].is_object());
    }
}
