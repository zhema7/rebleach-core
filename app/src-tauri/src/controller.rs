// 主控端应用：WebView UI + WebRTC 会话 + 本地媒体 WebSocket 推流
// 前端：WebView2 + WebCodecs 硬解 H.264 + 键鼠回传
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use axum::Router;
use axum::extract::State as AxumState;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use parking_lot::Mutex;
use rebleach_client::protocol::{self, ControlMsg, Role};
use rebleach_client::session::{self, EventSink, SessionConfig, SessionEvent};
use serde::Deserialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::UpdaterExt;
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

use crate::ctlcfg::{self, CtlConfig};
use crate::ai::tools::{AgentSession, FrameInfo, ObservedFrame, TermOutput, TermRegistry};
use crate::ai::vision::FrameCache;
use crate::lan::{self, LanDevice};
use crate::{parse_internal_ca, updater_url_from_server};

// ============================================================
// 媒体中枢：H.264 帧 → 本地 WebSocket（二进制）→ 前端 WebCodecs
// 不走 Tauri IPC：2880x1800 单帧几十 KB，JSON 序列化开销不可接受
// ============================================================
struct MediaHub {
    tx: broadcast::Sender<Arc<Vec<u8>>>,
    /// 最近一个关键帧（新连接前端立即补发，无需等下一个 GOP）
    last_key: Mutex<Option<Arc<Vec<u8>>>>,
}

impl MediaHub {
    fn new() -> Self {
        let (tx, _rx) = broadcast::channel(120);
        Self {
            tx,
            last_key: Mutex::new(None),
        }
    }

    fn publish(&self, key: bool, data: Vec<u8>) {
        let bytes = Arc::new(data);
        if key {
            *self.last_key.lock() = Some(bytes.clone());
        }
        let _ = self.tx.send(bytes); // 无订阅者时忽略
    }

    fn reset(&self) {
        *self.last_key.lock() = None;
    }
}

struct SessionHandle {
    task: tokio::task::JoinHandle<()>,
    input_tx: mpsc::UnboundedSender<ControlMsg>,
    /// 本机剪贴板轮询任务（断开时 abort）
    clip_task: tokio::task::JoinHandle<()>,
    peer_id: String,
    frame_cache: FrameCache,
    term_registry: TermRegistry,
    term_buffers: Arc<parking_lot::Mutex<std::collections::HashMap<u16, String>>>,
    next_agent_sid: AtomicU16,
    monitors: Arc<parking_lot::Mutex<Vec<rebleach_client::protocol::MonitorDesc>>>,
    clipboard: Arc<parking_lot::Mutex<Option<String>>>,
    /// UIA 请求等待表：id → 响应投递（被控端 UiResponse 按 id 回来）
    ui_pending: Arc<parking_lot::Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<(bool, serde_json::Value, String)>>>>,
    next_ui_id: std::sync::atomic::AtomicU64,
}

#[derive(Clone)]
pub struct ControllerSession {
    shared: Arc<parking_lot::Mutex<Option<Arc<SessionHandle>>>>,
}

impl ControllerSession {
    pub fn new(shared: Arc<parking_lot::Mutex<Option<Arc<SessionHandle>>>>) -> Self {
        Self { shared }
    }

    fn handle(&self) -> Result<Arc<SessionHandle>, String> {
        self.shared.lock().clone().ok_or_else(|| "当前没有已连接的被控设备，请先在主控端建立远程会话".into())
    }
}

#[async_trait::async_trait]
impl AgentSession for ControllerSession {
    fn peer_id(&self) -> Option<String> {
        self.shared.lock().as_ref().map(|h| h.peer_id.clone())
    }

    fn connected(&self) -> bool {
        self.shared.lock().is_some()
    }

    fn monitors(&self) -> Vec<rebleach_client::protocol::MonitorDesc> {
        self.shared.lock().as_ref().map(|h| h.monitors.lock().clone()).unwrap_or_default()
    }

    fn last_frame(&self) -> Option<FrameInfo> {
        self.shared.lock().as_ref().and_then(|h| h.frame_cache.info())
    }

    async fn send_control(&self, msg: ControlMsg) -> Result<(), String> {
        let h = self.handle()?;
        if matches!(
            msg,
            ControlMsg::MouseMove { .. }
                | ControlMsg::MouseDown { .. }
                | ControlMsg::MouseUp { .. }
                | ControlMsg::Wheel { .. }
                | ControlMsg::KeyDown { .. }
                | ControlMsg::KeyUp { .. }
                | ControlMsg::Clipboard { .. }
        ) {
            h.frame_cache.mark_action();
        }
        h.input_tx.send(msg).map_err(|e| format!("远控通道已断开: {e}"))
    }

    async fn request_keyframe(&self) -> Result<(), String> {
        self.send_control(ControlMsg::RequestKeyframe).await
    }

    async fn screenshot(&self, max_width: u32) -> Result<ObservedFrame, String> {
        let h = self.handle()?;
        h.frame_cache.activate();
        let session = self.clone();
        let frame = h.frame_cache
            .snapshot(max_width, move || {
                let s = session.clone();
                async move { s.request_keyframe().await }
            })
            .await?;
        frame.remember_coordinates(&h.frame_cache);
        Ok(frame)
    }

    async fn observe(&self, max_width: u32) -> Result<ObservedFrame, String> {
        let h = self.handle()?;
        h.frame_cache.activate();
        let session = self.clone();
        // 只等 1.2s：优先复用缓存帧，等不到就退回旧帧并由调用方标注帧龄。
        let frame = h.frame_cache
            .quick(
                max_width,
                std::time::Duration::from_millis(1200),
                move || {
                    let s = session.clone();
                    async move { s.request_keyframe().await }
                },
            )
            .await?;
        frame.remember_coordinates(&h.frame_cache);
        Ok(frame)
    }

    fn screenshot_size(&self) -> Option<(u32, u32)> {
        self.shared
            .lock()
            .as_ref()
            .and_then(|h| h.frame_cache.screenshot_size())
    }

    fn map_screenshot_point(&self, x: u32, y: u32) -> Result<(u32, u32), String> {
        self.handle()?.frame_cache.map_point(x, y)
    }

    fn invalidate_visual(&self) {
        if let Some(h) = self.shared.lock().as_ref() {
            h.frame_cache.invalidate_coords();
        }
    }

    async fn set_clipboard(&self, text: String) -> Result<(), String> {
        let h = self.handle()?;
        *h.clipboard.lock() = Some(text.clone());
        h.input_tx.send(ControlMsg::Clipboard { text }).map_err(|e| e.to_string())
    }

    fn remote_clipboard(&self) -> Option<String> {
        self.shared.lock().as_ref().and_then(|h| h.clipboard.lock().clone())
    }

    async fn ui(&self, op: &str, args: serde_json::Value, timeout: std::time::Duration) -> Result<serde_json::Value, String> {
        let h = self.handle()?;
        let id = h.next_ui_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = tokio::sync::oneshot::channel();
        h.ui_pending.lock().insert(id, tx);
        if let Err(e) = h.input_tx.send(ControlMsg::UiRequest {
            id,
            op: op.to_string(),
            args,
        }) {
            h.ui_pending.lock().remove(&id);
            return Err(format!("UIA 请求发送失败: {e}"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok((true, data, _))) => Ok(data),
            Ok(Ok((false, _, error))) => Err(if error.is_empty() {
                "被控端返回 UIA 失败（无详细原因）".into()
            } else {
                error
            }),
            Ok(Err(_)) => Err("UIA 响应通道已关闭（会话可能已断开）".into()),
            Err(_) => {
                h.ui_pending.lock().remove(&id);
                Err("等待被控端 UIA 响应超时：可能是不支持该能力的旧版 Agent，或目标界面不可访问".into())
            }
        }
    }

    async fn exec(&self, command: &str, timeout: std::time::Duration) -> Result<TermOutput, String> {
        let h = self.handle()?;
        if !session::term_available() {
            return Err("当前被控端未建立终端通道；请升级 Agent 或检查连接能力".into());
        }
        // 避开前端从 1 开始分配的人工终端 sid。
        let sid = 0x8000 | (h.next_agent_sid.fetch_add(1, Ordering::Relaxed) & 0x3fff);
        let mut rx = h.term_registry.subscribe(sid);
        let _term_lease = TermLease {
            registry: h.term_registry.clone(),
            sid,
            close_on_drop: AtomicBool::new(true),
        };
        // 旧会话/超时终端的输出缓冲不能串到新 sid。
        h.term_buffers.lock().remove(&sid);
        if !session::term_send(rebleach_client::term::TermMsg::Open {
            sid,
            shell: "cmd".into(),
            cols: 120,
            rows: 40,
            cwd: None,
        }) {
            return Err("终端通道发送失败".into());
        }
        // 等待被控端 TermOpened；不能固定睡眠后立即写入，否则慢机器会丢命令。
        let opened = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if rx.borrow_and_update().as_ref().is_some_and(|o| o.opened || o.error.is_some()) {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        }).await;
        if opened.is_err() {
            let _ = session::term_send(rebleach_client::term::TermMsg::Exit { sid, code: 1 });
            return Err("等待远程终端打开超时".into());
        }
        if let Some(out) = rx.borrow_and_update().clone() {
            if let Some(e) = out.error {
                return Err(format!("远程终端打开失败: {e}"));
            }
        }
        // 末尾不再跟 `exit`：退出码靠哨兵行回传，哨兵一到即判定完成。
        // 旧实现只认被控端 TermExit，终端真正退出的时机不可控（实测命令 1s 就跑完，
        // 却一直等到超时才返回 timed_out:true / exit_code:null）。
        let script = format!("@echo off\r\n{command}\r\necho RB_EXIT_CODE=%ERRORLEVEL%\r\n");
        if !session::term_send(rebleach_client::term::TermMsg::Data {
            sid,
            data: script.into_bytes(),
        }) {
            return Err("终端命令发送失败".into());
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut text = String::new();
        let mut code: Option<i32> = None;
        loop {
            if let Some(out) = rx.borrow_and_update().clone() {
                if let Some(e) = out.error {
                    let _ = session::term_send(rebleach_client::term::TermMsg::Exit { sid, code: 1 });
                    return Err(format!("远程终端错误: {e}"));
                }
                // 只取更长的文本：TermErr 等事件会带空 text，不能把已有输出覆盖掉。
                if out.text.len() >= text.len() {
                    text = out.text;
                }
                if out.code.is_some() {
                    code = out.code;
                    break;
                }
                // 增量解析哨兵：每次输出到达就尝试提取退出码，命中立即返回。
                if let Some(c) = extract_rb_exit_code(&text) {
                    code = Some(c);
                    break;
                }
            }
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                break;
            }
            match tokio::time::timeout(remain, rx.changed()).await {
                Err(_) => break,
                Ok(Err(_)) => break,
                Ok(Ok(())) => {}
            }
        }
        // 超时或通道关闭时再扫一次完整缓冲：命令可能刚好在截止前跑完，
        // 但哨兵行所在的那次数据还没通过 watch 通道投递过来。
        if code.is_none() {
            let buffered = h.term_buffers.lock().get(&sid).cloned().unwrap_or_default();
            if buffered.len() > text.len() {
                text = buffered;
            }
            code = extract_rb_exit_code(&text);
        }
        let timed_out = code.is_none();
        let _ = session::term_send(rebleach_client::term::TermMsg::Exit {
            sid,
            code: if timed_out { 1 } else { code.unwrap_or(0) },
        });
        Ok(TermOutput {
            text: clean_terminal_output(&text),
            code,
            timed_out,
            opened: true,
            error: None,
        })
    }
}

struct TermLease {
    registry: TermRegistry,
    sid: u16,
    close_on_drop: AtomicBool,
}

impl Drop for TermLease {
    fn drop(&mut self) {
        if self.close_on_drop.load(Ordering::Relaxed) {
            let _ = session::term_send(rebleach_client::term::TermMsg::Exit {
                sid: self.sid,
                code: 1,
            });
        }
        self.registry.release(self.sid);
    }
}

fn clean_terminal_output(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() { i += 1; }
                continue;
            }
            if i < bytes.len() { i += 1; }
            continue;
        }
        if bytes[i] == b'\r' || bytes[i] == 0x08 {
            i += 1;
            continue;
        }
        // 按 UTF-8 字符复制，避免中文被逐字节截断。
        let ch = raw[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out.lines()
        .filter(|line| {
            let t = line.trim();
            !t.is_empty()
                && !t.starts_with("Microsoft Windows")
                && !t.starts_with("(c) Microsoft")
                && !t.eq_ignore_ascii_case("Microsoft Corporation. All rights reserved.")
                && !t.starts_with("RB_EXIT_CODE=")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_rb_exit_code(raw: &str) -> Option<i32> {
    raw.lines().rev().find_map(|line| {
        line.trim().strip_prefix("RB_EXIT_CODE=")?.trim().parse().ok()
    })
}

#[cfg(test)]
mod exec_sentinel_tests {
    use super::{clean_terminal_output, extract_rb_exit_code};

    #[test]
    fn finds_sentinel_in_incremental_output() {
        // 被控端是逐块回传的：哨兵行可能出现在任意一次增量里，后面还可能跟提示符。
        let partial = "Microsoft Windows [版本 10.0]\r\nC:\\Users\\a>echo hi\r\nhi\r\n";
        assert_eq!(extract_rb_exit_code(partial), None);
        let done = format!("{partial}RB_EXIT_CODE=0\r\nC:\\Users\\a>");
        assert_eq!(extract_rb_exit_code(&done), Some(0));
    }

    #[test]
    fn parses_non_zero_and_negative_codes() {
        assert_eq!(extract_rb_exit_code("x\r\nRB_EXIT_CODE=2\r\n"), Some(2));
        assert_eq!(extract_rb_exit_code("RB_EXIT_CODE=-1\r\n"), Some(-1));
        // 多个哨兵时以最后一个为准（重跑同一条命令）
        assert_eq!(
            extract_rb_exit_code("RB_EXIT_CODE=1\r\nmore\r\nRB_EXIT_CODE=0\r\n"),
            Some(0)
        );
    }

    #[test]
    fn sentinel_line_is_hidden_from_tool_output() {
        let clean = clean_terminal_output("hi\r\nRB_EXIT_CODE=0\r\n");
        assert_eq!(clean, "hi");
    }
}

struct AppState {
    hub: Arc<MediaHub>,
    media_port: u16,
    session: Arc<parking_lot::Mutex<Option<Arc<SessionHandle>>>>,
    /// 更新清单端点（connect 时从信令服务器地址派生）
    updater_url: Mutex<Option<String>>,
    /// 主控端配置（本机 ID + 中转节点列表）
    ctl_cfg: Mutex<CtlConfig>,
    /// 主控端剪贴板同步开关（工具栏一键关闭，避免敏感内容外泄）
    clip_enabled: Arc<AtomicBool>,
    ai: crate::ai::AgentRuntime,
    agent_session: ControllerSession,
    ai_settings: Arc<parking_lot::Mutex<crate::ai::AiSettings>>,
}

// ============================================================
// 媒体 WebSocket
// ============================================================
async fn media_handler(
    ws: WebSocketUpgrade,
    AxumState(hub): AxumState<Arc<MediaHub>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| media_socket(socket, hub))
}

async fn media_socket(mut socket: WebSocket, hub: Arc<MediaHub>) {
    let mut rx = hub.tx.subscribe();

    // 先补发最近关键帧，保证解码器从 IDR 开始
    let cached = hub.last_key.lock().clone();
    if let Some(k) = cached {
        if socket
            .send(WsMessage::Binary(k.as_ref().clone().into()))
            .await
            .is_err()
        {
            return;
        }
    }

    loop {
        tokio::select! {
            recv = rx.recv() => match recv {
                Ok(b) => {
                    if socket.send(WsMessage::Binary(b.as_ref().clone().into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("媒体通道丢帧 {n} 帧（前端处理慢）");
                }
                Err(_) => break,
            },
            incoming = socket.recv() => match incoming {
                None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => break,
                _ => {}
            },
        }
    }
    info!("媒体连接关闭");
}

// ============================================================
// Tauri 命令
// ============================================================
#[tauri::command]
fn media_port(state: State<'_, AppState>) -> u16 {
    state.media_port
}

/// 前端日志转发到 Rust 日志（WebView console 在打包后不可见，排查必需）
#[tauri::command]
fn js_log(level: String, msg: String) {
    match level.as_str() {
        "error" => error!("[web] {msg}"),
        "warn" => warn!("[web] {msg}"),
        _ => info!("[web] {msg}"),
    }
}

#[tauri::command]
fn send_input(app: AppHandle, state: State<'_, AppState>, msg: ControlMsg) -> Result<(), String> {
    // 人工优先：只要检测到真人键鼠输入，立刻停止正在运行的智能体任务，
    // 避免人和模型同时操作同一桌面（点击/输入交错会让双方都失控）。
    if matches!(
        msg,
        ControlMsg::MouseMove { .. }
            | ControlMsg::MouseDown { .. }
            | ControlMsg::MouseUp { .. }
            | ControlMsg::Wheel { .. }
            | ControlMsg::KeyDown { .. }
            | ControlMsg::KeyUp { .. }
    ) && let Some(task) = state.ai.active_task()
        && !state.ai.is_cancelled(&task)
    {
        state.ai.stop_task();
        let reason = "检测到人工键鼠操作，智能体任务已停止";
        state.ai.push_event(&task.id, "human_override", serde_json::json!({ "reason": reason }));
        let _ = app.emit(
            "ai-event",
            serde_json::json!({
                "task_id": task.id, "kind": "human_override", "text": reason
            }),
        );
    }
    if let Some(h) = state.session.lock().as_ref() {
        if matches!(msg, ControlMsg::KeyDown { .. } | ControlMsg::KeyUp { .. }) {
            debug!("⌨️ 输入回传: {msg:?}");
        }
        h.input_tx.send(msg).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ConnectArgs {
    server: String,
    id: String,
    role: String,
    peer: Option<String>,
    fps: Option<u64>,
    /// STUN/TURN 服务器，逗号分隔：`stun:host:port,turn:user:pass@host:port`
    ice: Option<String>,
    /// 局域网直连验证码（LAN 模式必填）
    auth: Option<String>,
}

#[tauri::command]
async fn connect(
    app: AppHandle,
    state: State<'_, AppState>,
    args: ConnectArgs,
) -> Result<(), String> {
    if args.id.trim().is_empty() {
        return Err("设备 ID 不能为空".into());
    }
    let role = protocol::role_from_str(&args.role);
    let peer_id = if role == Role::Controller {
        args.peer.clone().unwrap_or_else(|| "unknown".into())
    } else {
        args.id.clone()
    };

    // 结束旧会话
    state.ai.reset_connection();
    if let Some(h) = state.session.lock().take() {
        h.task.abort();
        h.clip_task.abort();
        h.frame_cache.reset();
    }
    #[cfg(windows)]
    crate::win_key_hook::stop();
    state.hub.reset();
    let _ = app.emit("status", "正在连接…".to_string());

    // 剪贴板防回环：写入本机剪贴板的对端内容不再回发
    let clip_last = Arc::new(Mutex::new(String::new()));

    let hub = state.hub.clone();
    let app_sink = app.clone();
    let clip_sink = clip_last.clone();
    let clip_on = state.clip_enabled.clone();
    let frame_cache = crate::ai::vision::FrameCache::new();
    let cache_for_sink = frame_cache.clone();
    let monitors = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let monitors_for_sink = monitors.clone();
    let clipboard = Arc::new(parking_lot::Mutex::new(None));
    let clipboard_for_sink = clipboard.clone();
    let ai_for_sink = state.ai.clone();
    let term_registry = TermRegistry::default();
    let term_registry_for_sink = term_registry.clone();
    let term_buffers: Arc<parking_lot::Mutex<std::collections::HashMap<u16, String>>> =
        Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
    let term_buffers_for_sink = term_buffers.clone();
    let ui_pending: Arc<parking_lot::Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<(bool, serde_json::Value, String)>>>> =
        Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
    let ui_pending_for_sink = ui_pending.clone();
    let sink: EventSink = Arc::new(move |ev| match ev {
        SessionEvent::Status(s) => {
            let _ = app_sink.emit("status", s);
        }
        SessionEvent::Video { key, mut data } => {
            cache_for_sink.on_video(key, &data);
            // 前端包格式 [1B key][Annex-B]：session 已剥掉 key 字节，这里补回
            let mut packet = Vec::with_capacity(data.len() + 1);
            packet.push(key as u8);
            packet.append(&mut data);
            hub.publish(key, packet);
        }
        SessionEvent::Monitors(list) => {
            *monitors_for_sink.lock() = list.clone();
            let _ = app_sink.emit("monitors", list);
        }
        SessionEvent::Stats {
            fps,
            kbps,
            buffered,
        } => {
            let _ = app_sink.emit(
                "netstats",
                serde_json::json!({ "fps": fps, "kbps": kbps, "buffered": buffered }),
            );
        }
        SessionEvent::Clipboard(text) => {
            *clipboard_for_sink.lock() = Some(text.clone());
            *clip_sink.lock() = text.clone();
            if !clip_on.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(mut cb) = arboard::Clipboard::new() {
                let _ = cb.set_text(&text);
            }
        }
        SessionEvent::Log { level, msg } => {
            // 被控端的操作结果（增删虚拟屏等）透传到前端状态栏
            let _ = app_sink.emit(
                "peer-log",
                serde_json::json!({ "level": level, "msg": msg }),
            );
        }
        SessionEvent::DriverStatus {
            has_driver,
            active_count,
            driver_kind,
            hint,
        } => {
            let _ = app_sink.emit(
                "driver-status",
                serde_json::json!({
                    "has_driver": has_driver,
                    "active_count": active_count,
                    "driver_kind": driver_kind,
                    "hint": hint,
                }),
            );
        }
        SessionEvent::Link {
            kind,
            detail,
            rtt_ms,
        } => {
            let _ = app_sink.emit(
                "link-info",
                serde_json::json!({ "kind": kind, "detail": detail, "rtt_ms": rtt_ms }),
            );
        }
        SessionEvent::Ended(reason) => {
            // 主控端断线/被驱逐 → 前端自动回主页面（保留上次输入）
            ai_for_sink.reset_connection();
            let _ = app_sink.emit("session-ended", reason);
        }
        SessionEvent::TermReady => {
            let _ = app_sink.emit("term-ready", ());
        }
        SessionEvent::UiResponse {
            id,
            ok,
            data,
            error,
        } => {
            // 只投递给还在等的那次调用；超时后已移除的响应直接丢弃。
            if let Some(tx) = ui_pending_for_sink.lock().remove(&id) {
                let _ = tx.send((ok, data, error));
            }
        }
        SessionEvent::TermOpened { sid } => {
            term_registry_for_sink.publish(sid, TermOutput {
                text: String::new(),
                code: None,
                timed_out: false,
                opened: true,
                error: None,
            });
            let _ = app_sink.emit("term-opened", serde_json::json!({ "sid": sid }));
        }
        SessionEvent::TermData { sid, data } => {
            if !data.is_empty() {
                let mut buffers = term_buffers_for_sink.lock();
                let all = buffers.entry(sid).or_default();
                all.push_str(&data);
                // 防止失控命令无限占用主控内存；只保留最近 256 KiB。
                if all.len() > 256 * 1024 {
                    let skip = all.len() - 256 * 1024;
                    let mut at = skip;
                    while at < all.len() && !all.is_char_boundary(at) { at += 1; }
                    all.drain(..at);
                }
                let clean = all
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                term_registry_for_sink.publish(sid, TermOutput {
                    text: clean,
                    code: None,
                    timed_out: false,
                    opened: true,
                    error: None,
                });
            }
            let _ = app_sink.emit("term-data", serde_json::json!({ "sid": sid, "data": data }));
        }
        SessionEvent::TermExit { sid, code } => {
            let text = term_buffers_for_sink.lock().get(&sid).cloned().unwrap_or_default();
            term_registry_for_sink.publish(sid, TermOutput {
                text,
                code: Some(code),
                timed_out: false,
                opened: true,
                error: None,
            });
            let _ = app_sink.emit("term-exit", serde_json::json!({ "sid": sid, "code": code }));
        }
        SessionEvent::TermErr { sid, msg } => {
            term_registry_for_sink.publish(sid, TermOutput {
                text: String::new(),
                code: None,
                timed_out: false,
                opened: false,
                error: Some(msg.clone()),
            });
            let _ = app_sink.emit("term-err", serde_json::json!({ "sid": sid, "msg": msg }));
        }
    });

    let cfg = SessionConfig {
        server: args.server.clone(),
        id: args.id,
        role,
        peer: args.peer,
        fps: args.fps.unwrap_or(15).clamp(1, 60),
        ice_servers: args.ice.map(|s| vec![s]).unwrap_or_default(),
        key_file: Some(ctlcfg::identity_path()), // %APPDATA%/rebleach-controller/identity.json
        auth: args.auth.filter(|a| !a.trim().is_empty()),
    };
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    // WebView 收不到系统 Win 键：装原生低层钩子，把 Win 按下/抬起投递到被控端
    #[cfg(windows)]
    crate::win_key_hook::start(input_tx.clone());

    // 更新检查：端点从信令服务器地址派生，失败静默忽略（不影响会话）
    // 局域网直连（ws://）不派生更新端点
    let upd_url = if args.server.starts_with("wss://") {
        updater_url_from_server(&args.server)
    } else {
        None
    };
    *state.updater_url.lock() = upd_url.clone();
    if let Some(url) = upd_url {
        let app_upd = app.clone();
        tokio::spawn(async move {
            let Ok(endpoint) = url.parse() else { return };
            let Ok(updater) = app_upd
                .updater_builder()
                .endpoints(vec![endpoint])
                .and_then(|b| {
                    b.configure_client(|cb| match parse_internal_ca() {
                        Some(ca) => cb.add_root_certificate(ca),
                        None => cb,
                    })
                    .build()
                })
            else {
                return;
            };
            match updater.check().await {
                Ok(Some(u)) => {
                    info!("⬆️ 发现新版本 {}", u.version);
                    let _ = app_upd.emit("update-available", u.version.clone());
                }
                Ok(None) => debug!("已是最新版本"),
                Err(e) => debug!("更新检查失败（忽略）: {e}"),
            }
        });
    }

    // 本机剪贴板轮询 → 同步到对端（1s 周期，内容变化才发，防回环靠 clip_last）
    let clip_poll = clip_last.clone();
    let clip_tx = input_tx.clone();
    let clip_switch = state.clip_enabled.clone();
    let clip_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            tick.tick().await;
            if !clip_switch.load(Ordering::Relaxed) {
                continue;
            }
            let Ok(mut cb) = arboard::Clipboard::new() else {
                continue;
            };
            let Ok(text) = cb.get_text() else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            {
                let mut last = clip_poll.lock();
                if *last == text {
                    continue;
                }
                *last = text.clone();
            }
            if clip_tx.send(ControlMsg::Clipboard { text }).is_err() {
                break;
            }
        }
    });

    let app_task = app.clone();
    let is_controller = role == Role::Controller;
    let task = tokio::spawn(async move {
        if let Err(e) = session::run_session(cfg, input_rx, sink).await {
            error!("会话结束: {e:#}");
            let _ = app_task.emit("status", format!("会话结束: {e}"));
            if is_controller {
                // 连接失败/信令断开时也回到主页面，避免停在黑屏会话页
                let _ = app_task.emit("session-ended", format!("{e}"));
            }
        }
    });

    let peer_id = peer_id;
    state.session.lock().replace(Arc::new(SessionHandle {
        task,
        input_tx,
        clip_task,
        peer_id,
        frame_cache,
        term_registry,
        term_buffers: term_buffers.clone(),
        next_agent_sid: AtomicU16::new(1),
        monitors,
        clipboard,
        ui_pending,
        next_ui_id: std::sync::atomic::AtomicU64::new(0),
    }));
    Ok(())
}

#[tauri::command]
fn disconnect(app: AppHandle, state: State<'_, AppState>) {
    state.ai.reset_connection();
    if let Some(h) = state.session.lock().take() {
        h.task.abort();
        h.clip_task.abort();
        h.frame_cache.reset();
    }
    #[cfg(windows)]
    crate::win_key_hook::stop();
    state.hub.reset();
    let _ = app.emit("status", "已断开".to_string());
}

/// 主控端全屏（工具栏按钮 / Esc 退出）
#[tauri::command]
fn set_fullscreen(window: tauri::WebviewWindow, on: bool) -> Result<(), String> {
    window.set_fullscreen(on).map_err(|e| e.to_string())
}

/// 剪贴板同步开关：关闭后不再读写本机剪贴板
#[tauri::command]
fn ai_get_settings(state: State<'_, AppState>) -> crate::ai::AiSettings {
    state.ai_settings.lock().clone()
}

#[tauri::command]
fn ai_save_settings(
    state: State<'_, AppState>,
    mut settings: crate::ai::AiSettings,
) -> Result<(), String> {
    settings.max_steps = settings.max_steps.clamp(1, crate::ai::MAX_AGENT_STEPS);
    let path = ai_settings_path()?;
    let json = serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| e.to_string())?;
    *state.ai_settings.lock() = settings;
    Ok(())
}

#[tauri::command]
fn ai_stop(state: State<'_, AppState>) {
    state.ai.stop_task();
}

#[tauri::command]
fn ai_approvals(state: State<'_, AppState>) -> Vec<crate::ai::ApprovalRequest> {
    state.ai.pending_approvals()
}

#[tauri::command]
fn ai_decide(state: State<'_, AppState>, decision: crate::ai::ApprovalDecision) -> Result<(), String> {
    state.ai.decide(decision)
}

#[tauri::command]
fn ai_events(state: State<'_, AppState>, after: Option<usize>) -> serde_json::Value {
    let (events, next) = state.ai.events_since(after.unwrap_or(0));
    serde_json::json!({ "events": events, "next": next })
}

#[tauri::command]
fn ai_mcp_config() -> Result<serde_json::Value, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "command": exe.to_string_lossy(),
        "args": ["--mcp-stdio"],
        "config": {
            "mcpServers": {
                "rebleach": {
                    "command": exe.to_string_lossy(),
                    "args": ["--mcp-stdio"]
                }
            }
        }
    }))
}

#[tauri::command]
async fn ai_run_task(
    app: AppHandle,
    state: State<'_, AppState>,
    goal: String,
) -> Result<String, String> {
    let goal = goal.trim().to_string();
    if goal.is_empty() {
        return Err("任务内容不能为空".into());
    }
    let settings = state.ai_settings.lock().clone();
    let task = state.ai.start_task()?;
    let runtime = state.ai.clone();
    let session: Arc<dyn AgentSession> = Arc::new(state.agent_session.clone());
    let shots_dir = ctlcfg::config_dir()?.join("agent-shots");
    let app_emit = app.clone();
    let task_id = task.id.clone();
    let task_id_for_return = task_id.clone();

    // 立即返回 task id，模型循环在后台执行；UI 通过 ai_events 或事件订阅获取进度。
    tauri::async_runtime::spawn(async move {
        let runner = match crate::ai::model::ModelRunner::new(settings) {
            Ok(r) => r,
            Err(e) => {
                let _ = app_emit.emit("ai-event", serde_json::json!({
                    "task_id": task_id.clone(), "kind": "task_error", "text": e
                }));
                runtime.finish_task(&task_id);
                return;
            }
        };
        let rt = runtime.clone();
        let tid = task_id.clone();
        let emit_app = app_emit.clone();
        let emit = move |event: serde_json::Value| {
            let _ = emit_app.emit("ai-event", event);
        };
        match runner.run(rt, session, task, goal, shots_dir, emit).await {
            Ok(summary) => {
                runtime.push_event(&tid, "task_done", serde_json::json!({ "summary": summary }));
                let _ = app_emit.emit("ai-event", serde_json::json!({
                    "task_id": tid, "kind": "task_done", "text": summary
                }));
            }
            Err(e) => {
                runtime.push_event(&tid, "task_error", serde_json::json!({ "error": e }));
                let _ = app_emit.emit("ai-event", serde_json::json!({
                    "task_id": tid, "kind": "task_error", "text": e
                }));
            }
        }
        runtime.finish_task(&tid);
    });
    Ok(task_id_for_return)
}

fn ai_settings_path() -> Result<std::path::PathBuf, String> {
    Ok(ctlcfg::config_dir()?.join("ai-settings.json"))
}

fn load_ai_settings() -> crate::ai::AiSettings {
    let Ok(path) = ai_settings_path() else {
        return crate::ai::AiSettings::default();
    };
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

#[tauri::command]
fn set_clipboard_enabled(state: State<'_, AppState>, on: bool) {
    state.clip_enabled.store(on, Ordering::Relaxed);
}

/// 打开一个终端标签页（sid 由主控端分配，同一会话内复用 term 通道）
#[tauri::command]
fn term_open(sid: u16, cols: u16, rows: u16, shell: Option<String>, cwd: Option<String>) -> Result<(), String> {
    if !session::term_available() {
        return Err("终端通道未建立".into());
    }
    let ok = session::term_send(rebleach_client::term::TermMsg::Open {
        sid,
        shell: shell.unwrap_or_else(|| "cmd".into()),
        cols,
        rows,
        cwd,
    });
    if ok { Ok(()) } else { Err("发送终端请求失败".into()) }
}

#[tauri::command]
fn term_input(sid: u16, data: String) {
    let _ = session::term_send(rebleach_client::term::TermMsg::Data {
        sid,
        data: data.into_bytes(),
    });
}

#[tauri::command]
fn term_resize(sid: u16, cols: u16, rows: u16) {
    let _ = session::term_send(rebleach_client::term::TermMsg::Resize { sid, cols, rows });
}

#[tauri::command]
fn term_close(sid: u16) {
    let _ = session::term_send(rebleach_client::term::TermMsg::Exit { sid, code: 0 });
}

/// 远端画面截图 → 图片文件夹（主控端本地保存）
#[tauri::command]
fn save_screenshot(data: String) -> Result<String, String> {
    use base64::Engine;
    let b64 = data
        .split_once(',')
        .map(|(_, b)| b)
        .unwrap_or(data.as_str());
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| format!("截图数据无效: {e}"))?;
    let dir = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Pictures")
        .join("Rebleach");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("rebleach-{ts}.png"));
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path.display().to_string())
}

// ============================================================
// 节点管理 / 局域网发现
// ============================================================
#[tauri::command]
fn ctl_config(state: State<'_, AppState>) -> CtlConfig {
    state.ctl_cfg.lock().clone()
}

/// 保存节点列表与当前选用节点（内置节点不可删由前端保证，这里兜底）
#[tauri::command]
fn ctl_save(state: State<'_, AppState>, cfg: CtlConfig) -> Result<CtlConfig, String> {
    let mut next = cfg;
    next.nodes.retain(|n| !n.url.trim().is_empty());
    if !next
        .nodes
        .iter()
        .any(|n| n.builtin && n.url == ctlcfg::DEFAULT_NODE_URL)
    {
        next.nodes.insert(
            0,
            ctlcfg::Node {
                name: ctlcfg::DEFAULT_NODE_NAME.to_string(),
                url: ctlcfg::DEFAULT_NODE_URL.to_string(),
                builtin: true,
            },
        );
    }
    if !next.nodes.iter().any(|n| n.url == next.active) {
        next.active = ctlcfg::DEFAULT_NODE_URL.to_string();
    }
    ctlcfg::save(&next)?;
    *state.ctl_cfg.lock() = next.clone();
    Ok(next)
}

/// 局域网发现：UDP 广播收集在线被控端（~1.5s）
#[tauri::command]
async fn lan_discover() -> Vec<LanDevice> {
    lan::discover().await
}

/// 下载并安装更新，完成后重启（端点用 connect 时派生的那一个）
#[tauri::command]
async fn install_update(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let url = state
        .updater_url
        .lock()
        .clone()
        .ok_or("更新端点未知（尚未连接过服务器）")?;
    let endpoint = url.parse().map_err(|_| "更新端点无效")?;
    let updater = app
        .updater_builder()
        .endpoints(vec![endpoint])
        .and_then(|b| {
            b.configure_client(|cb| match parse_internal_ca() {
                Some(ca) => cb.add_root_certificate(ca),
                None => cb,
            })
            .build()
        })
        .map_err(|e| e.to_string())?;
    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Err("已是最新版本".into());
    };
    let _ = app.emit("status", format!("正在下载更新 v{}…", update.version));
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    app.restart();
}

// ============================================================
// 接入配置：服务端管理凭据 + SSH 公钥 / config / 安装令牌
// ============================================================
#[derive(serde::Serialize)]
struct AccessInfo {
    /// 当前节点信令地址（ws/wss）
    server: String,
    /// 对应 HTTP 管理地址
    server_http: String,
    id: String,
    pubkey: String,
    private_path: String,
    public_path: String,
    admin_user: String,
    admin_configured: bool,
}

#[derive(serde::Serialize)]
struct EnrollTokenInfo {
    token: String,
    expires_at: i64,
    command: String,
}

/// 取当前节点的服务端地址与主控端身份/管理员凭据
fn access_context(state: &AppState) -> (String, String, String, String) {
    let cfg = state.ctl_cfg.lock().clone();
    (
        cfg.active.clone(),
        cfg.id.clone(),
        cfg.admin_user.clone(),
        cfg.admin_pass.clone(),
    )
}

fn require_admin(user: &str, pass: &str) -> Result<(), String> {
    if user.trim().is_empty() || pass.is_empty() {
        return Err("请先填写管理员账号与密码".into());
    }
    Ok(())
}

/// 接入信息：服务器地址、主控端 ID、SSH 公钥（缺密钥时自动生成）
#[tauri::command]
fn access_info(state: State<'_, AppState>) -> Result<AccessInfo, String> {
    let (server, id, admin_user, admin_pass) = access_context(&state);
    let key = rebleach_client::cli::ensure_operator_key(&id).map_err(|e| format!("{e:#}"))?;
    Ok(AccessInfo {
        server_http: rebleach_client::cli::signaling_to_http(&server),
        server,
        id,
        pubkey: key.pubkey,
        private_path: key.private_path.display().to_string(),
        public_path: key.public_path.display().to_string(),
        admin_configured: !admin_user.trim().is_empty() && !admin_pass.is_empty(),
        admin_user,
    })
}

/// 把本机主控端公钥登记到服务端（被控端按有效授权拉取）
#[tauri::command]
async fn access_register_key(state: State<'_, AppState>) -> Result<String, String> {
    let (server, id, user, pass) = access_context(&state);
    require_admin(&user, &pass)?;
    let pubkey = rebleach_client::cli::ensure_operator_key(&id)
        .map_err(|e| format!("{e:#}"))?
        .pubkey;
    let id_out = id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rebleach_client::cli::register_ssh_key(&server, &user, &pass, &id, &pubkey)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))?;
    Ok(format!("已登记主控端 {id_out} 的公钥"))
}

/// 按当前有效授权生成 ~/.ssh/config.d/rebleach.conf
#[tauri::command]
async fn access_write_ssh_config(
    state: State<'_, AppState>,
    backend: Option<String>,
    ssh_user: Option<String>,
) -> Result<rebleach_client::cli::SshConfigOutcome, String> {
    let (server, id, user, pass) = access_context(&state);
    require_admin(&user, &pass)?;
    let backend = match backend.as_deref().unwrap_or("builtin") {
        "sshd" | "tcp" => rebleach_client::cli::SshBackend::Sshd,
        _ => rebleach_client::cli::SshBackend::BuiltIn,
    };
    tauri::async_runtime::spawn_blocking(move || {
        rebleach_client::cli::write_grants_ssh_config(
            &server,
            &user,
            &pass,
            &id,
            backend,
            ssh_user,
            "rebleach-proxy",
            None,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

/// 生成安装令牌，返回一键安装命令
#[tauri::command]
async fn access_new_enroll_token(
    state: State<'_, AppState>,
    note: String,
    ttl_secs: u64,
) -> Result<EnrollTokenInfo, String> {
    let (server, _id, user, pass) = access_context(&state);
    require_admin(&user, &pass)?;
    let http = rebleach_client::cli::signaling_to_http(&server);
    let (token, expires_at) = tauri::async_runtime::spawn_blocking(move || {
        rebleach_client::cli::create_enroll_token(&server, &user, &pass, &note, ttl_secs)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))?;
    let command = format!("irm \"{http}/bootstrap/install.ps1?token={token}\" | iex");
    Ok(EnrollTokenInfo {
        token,
        expires_at,
        command,
    })
}

// ============================================================
// 入口
// ============================================================
fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

pub fn run() {
    // 媒体端口同步绑定，确保前端首次 invoke 前端口已确定
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定媒体端口失败");
    let port = listener.local_addr().expect("读取媒体端口失败").port();
    listener.set_nonblocking(true).expect("设置非阻塞失败");

    let hub = Arc::new(MediaHub::new());
    let hub_srv = hub.clone();
    tauri::async_runtime::spawn(async move {
        let Ok(l) = tokio::net::TcpListener::from_std(listener) else {
            error!("媒体端口转换失败");
            return;
        };
        let router = Router::new()
            .route("/stream", get(media_handler))
            .with_state(hub_srv);
        info!("🎞️ 媒体服务 ws://127.0.0.1:{port}/stream");
        if let Err(e) = axum::serve(l, router).await {
            error!("媒体服务退出: {e}");
        }
    });

    // 主控端配置：首次启动生成主控 ID + 写入默认节点
    let cfg = ctlcfg::load();
    if let Err(e) = ctlcfg::save(&cfg) {
        warn!("写入主控端配置失败: {e}");
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage({
            let session = Arc::new(parking_lot::Mutex::new(None));
            let agent_session = ControllerSession::new(session.clone());
            AppState {
                hub,
                media_port: port,
                session,
                updater_url: Mutex::new(None),
                ctl_cfg: Mutex::new(cfg),
                clip_enabled: Arc::new(AtomicBool::new(true)),
                ai: crate::ai::AgentRuntime::default(),
                agent_session,
                ai_settings: Arc::new(parking_lot::Mutex::new(load_ai_settings())),
            }
        })
        .setup(|app| {
            // 本地 MCP 桥：只监听回环地址，Token 不写入日志。
            {
                let handle = app.handle().clone();
                let state = app.state::<AppState>();
                let token = crate::ai::bridge::read_or_create_token()?;
                let bridge_state = crate::ai::bridge::BridgeState {
                    session: Arc::new(state.agent_session.clone()),
                    runtime: state.ai.clone(),
                    settings: state.ai_settings.clone(),
                    shots_dir: ctlcfg::config_dir()?.join("agent-shots"),
                    token: token.clone(),
                    client_id: uuid::Uuid::new_v4().simple().to_string(),
                };
                match crate::ai::bridge::start_http(bridge_state) {
                    Ok(port) => {
                        let _ = crate::ai::bridge::write_port(port);
                        info!("智能体 MCP 本地桥已启动: 127.0.0.1:{port}");
                    }
                    Err(e) => warn!("智能体 MCP 桥启动失败: {e}"),
                }
                let _ = handle;
            }
            // 托盘：双击进主界面；菜单可打开/退出
            let show = MenuItem::with_id(app, "show", "打开主界面", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let mut tray = TrayIconBuilder::with_id("main")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("Rebleach 主控端")
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "show" => show_main(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if matches!(ev, TrayIconEvent::DoubleClick { .. }) {
                        show_main(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon().cloned() {
                tray = tray.icon(icon);
            }
            tray.build(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            media_port,
            js_log,
            send_input,
            connect,
            disconnect,
            install_update,
            set_fullscreen,
            set_clipboard_enabled,
            ai_get_settings,
            ai_save_settings,
            ai_run_task,
            ai_stop,
            ai_approvals,
            ai_decide,
            ai_events,
            ai_mcp_config,
            save_screenshot,
            ctl_config,
            ctl_save,
            access_info,
            access_register_key,
            access_write_ssh_config,
            access_new_enroll_token,
            lan_discover,
            term_open,
            term_input,
            term_resize,
            term_close
        ])
        .run(tauri::generate_context!())
        .expect("Tauri 启动失败");
}

/// 联网验证：内置 CA 能让 reqwest 通过自签证书校验并拉到更新清单。
/// 默认 ignore（依赖公网环境），需要时跑 `cargo test -p rebleach-app -- --ignored`
#[cfg(test)]
mod updater_tls_tests {
    use crate::{init_tls_provider, parse_internal_ca};

    #[test]
    #[ignore]
    fn pinned_ca_can_fetch_manifest() {
        init_tls_provider();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let ca = parse_internal_ca().expect("内置 CA 解析失败");
            let client = reqwest::Client::builder()
                .add_root_certificate(ca)
                .build()
                .unwrap();
            let resp = client
                .get("https://updates.example.com/api/v1/updater/latest.json")
                .send()
                .await
                .unwrap_or_else(|e| panic!("请求失败（自签证书未被信任？）: {e}"));
            assert!(resp.status().is_success(), "状态码 {}", resp.status());
            let body: serde_json::Value = resp.json().await.unwrap();
            assert!(body["version"].is_string(), "清单格式异常: {body}");
        });
    }
}
