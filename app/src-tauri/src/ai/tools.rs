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
        json!([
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
        ])
    }

    pub fn risk(name: &str, args: &Value) -> &'static str {
        match name {
            "rb_status" | "rb_list_monitors" | "rb_screenshot" | "rb_clipboard_get" | "rb_wait"
            | "rb_done" | "rb_target" | "rb_seat_observe" => "read",
            "rb_switch_monitor" | "rb_seat_start" | "rb_seat_stop" => "normal",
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
                Ok(json!({
                    "target": ctx.target,
                    "approval": format!("{:?}", ctx.approval),
                    "grant": grant,
                    "seat": seat,
                    "window_wired": ctx.router.window_wired(),
                    "note": "Seat/窗口未接线时 L1/L2 操作会明确失败，不会静默回退前台。"
                }))
            }
            "rb_seat_start" => {
                let seat = ctx
                    .router
                    .seat()
                    .ok_or("后台 Seat 尚未接线（L2 SeatSession 未注入）")?;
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
                let status = seat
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
                    .await?;
                Ok(json!({ "status": "accepted", "seat": status }))
            }
            "rb_seat_observe" => {
                let seat = ctx
                    .router
                    .seat()
                    .ok_or("后台 Seat 尚未接线（L2 SeatSession 未注入）")?;
                let max_width = args
                    .get("max_width")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1280)
                    .clamp(640, 1920) as u32;
                let observation = seat.observe(max_width).await?;
                Ok(json!({
                    "seat_id": seat.id(),
                    "capture_id": observation.capture_id,
                    "mime": observation.mime,
                    "width": observation.width,
                    "height": observation.height,
                    "image_base64": observation.image_base64,
                    "active_window": observation.active_window,
                }))
            }
            "rb_seat_stop" => {
                let seat = ctx
                    .router
                    .seat()
                    .ok_or("后台 Seat 尚未接线（L2 SeatSession 未注入）")?;
                seat.stop().await?;
                Ok(json!({ "status": "stopped", "seat": seat.status() }))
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
        "rb_target" | "rb_seat_start" | "rb_seat_observe" | "rb_seat_stop"
    )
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
}
