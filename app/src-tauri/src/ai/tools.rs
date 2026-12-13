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
            | "rb_done" => "read",
            "rb_switch_monitor" => "normal",
            "rb_exec" => "high",
            "rb_key" => {
                let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                if ["alt+f4", "control+alt+delete", "control+shift+escape", "win+l", "meta+l"]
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

        match name {
            "rb_status" => Ok(json!({
                "device_id": ctx.device_id(),
                "connected": ctx.session.connected(),
                "frame": ctx.session.last_frame().map(|f| json!({
                    "width": f.width,
                    "height": f.height,
                    "age_ms": f.captured_at.elapsed().as_millis() as u64,
                })),
                "monitors": ctx.session.monitors(),
            })),
            "rb_list_monitors" => Ok(json!({ "monitors": ctx.session.monitors() })),
            "rb_switch_monitor" => {
                let index = require_u32(&args, "index")?;
                let known = ctx.session.monitors().iter().any(|m| m.index == index);
                if !known {
                    return Err(format!("显示器 #{index} 不存在，请先调用 rb_list_monitors"));
                }
                ctx.session.send_control(ControlMsg::SwitchMonitor { index }).await?;
                ctx.session.invalidate_visual();
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok(accepted("switch_monitor", json!({
                    "index": index,
                    "note": "已请求切换；必须重新 rb_screenshot，旧坐标已失效。"
                })))
            },
            "rb_screenshot" => {
                let max_width = args.get("max_width").and_then(|v| v.as_u64()).unwrap_or(1280) as u32;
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
                let button = match args.get("button").and_then(|v| v.as_str()).unwrap_or("left") {
                    "right" => 1,
                    "middle" => 2,
                    _ => 0,
                };
                let (rx, ry) = ctx.session.map_screenshot_point(x, y)?;
                ctx.session.send_control(ControlMsg::MouseMove { x: rx, y: ry }).await?;
                ctx.session.send_control(ControlMsg::MouseDown { b: button }).await?;
                ctx.session.send_control(ControlMsg::MouseUp { b: button }).await?;
                if args.get("double").and_then(|v| v.as_bool()).unwrap_or(false) {
                    ctx.session.send_control(ControlMsg::MouseDown { b: button }).await?;
                    ctx.session.send_control(ControlMsg::MouseUp { b: button }).await?;
                }
                wait_after_action().await;
                Ok(accepted("click", json!({ "x": x, "y": y })))
            }
            "rb_move" => {
                let x = require_u32(&args, "x")?;
                let y = require_u32(&args, "y")?;
                let (rx, ry) = ctx.session.map_screenshot_point(x, y)?;
                ctx.session.send_control(ControlMsg::MouseMove { x: rx, y: ry }).await?;
                Ok(accepted("move", json!({ "x": x, "y": y, "remote_x": rx, "remote_y": ry })))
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
                let text = args.get("text").and_then(|v| v.as_str()).ok_or("缺少 text")?;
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
                let text = args.get("text").and_then(|v| v.as_str()).ok_or("缺少 text")?;
                ctx.session.set_clipboard(text.into()).await?;
                Ok(accepted("clipboard_set", json!({ "chars": text.chars().count() })))
            }
            "rb_exec" => {
                let command = args.get("command").and_then(|v| v.as_str()).ok_or("缺少 command")?;
                let secs = args.get("timeout_secs").and_then(|v| v.as_u64()).unwrap_or(30).clamp(1, 120);
                let out = ctx.session.exec(command, Duration::from_secs(secs)).await?;
                Ok(json!({
                    "output": truncate(&out.text, 16_000),
                    "exit_code": out.code,
                    "timed_out": out.timed_out,
                }))
            }
            "rb_wait" => {
                let ms = args.get("ms").and_then(|v| v.as_u64()).unwrap_or(800).clamp(100, 5000);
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
    let ascii_single_line = text.is_ascii()
        && !text.contains(['\n', '\r', ' '])
        && text.len() <= 80;
    if ascii_single_line {
        for c in text.chars() {
            // 空格、标点等由被控端按虚拟键映射处理；换行和 Unicode 走粘贴。
            let k = c.to_string();
            session.send_control(ControlMsg::KeyDown { k: k.clone(), mods: vec![] }).await?;
            session.send_control(ControlMsg::KeyUp { k, mods: vec![] }).await?;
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
    session.send_control(ControlMsg::KeyDown { k: key.clone(), mods: mods.clone() }).await?;
    // KeyUp 不负责释放 mods；必须逐个反向松开，否则 Ctrl/Shift 会卡住。
    session.send_control(ControlMsg::KeyUp { k: key, mods: vec![] }).await?;
    for m in mods.into_iter().rev() {
        session.send_control(ControlMsg::KeyUp { k: m, mods: vec![] }).await?;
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

fn action_summary(name: &str, args: &Value) -> String {
    match name {
        "rb_click" => format!(
            "点击 ({}, {}) {}",
            args.get("x").and_then(|v| v.as_u64()).unwrap_or(0),
            args.get("y").and_then(|v| v.as_u64()).unwrap_or(0),
            args.get("button").and_then(|v| v.as_str()).unwrap_or("left")
        ),
        "rb_type" => {
            let n = args.get("text").and_then(|v| v.as_str()).unwrap_or("").chars().count();
            format!("输入 {n} 个字符")
        }
        "rb_key" => format!("发送按键 {}", args.get("key").and_then(|v| v.as_str()).unwrap_or("")),
        "rb_exec" => format!(
            "执行命令: {}",
            truncate(args.get("command").and_then(|v| v.as_str()).unwrap_or(""), 220)
        ),
        "rb_clipboard_set" => "写入远端剪贴板".into(),
        "rb_scroll" => format!("滚轮 {}", args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0)),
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
