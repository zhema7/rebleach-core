// 本机 MCP 桥：stdio 适配器通过 127.0.0.1 调用正在运行的主控端。
// 不在 stdio 进程里建立第二条 WebRTC 会话。

use std::net::TcpListener;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};

use super::grant::GrantStore;
use super::target::{ExecutionTarget, TargetRouter};
use super::tools::{AgentSession, Tools};
use super::{AgentRuntime, AiSettings, ApprovalMode, ToolContext};

#[derive(Clone)]
pub struct BridgeState {
    pub session: Arc<dyn AgentSession>,
    pub runtime: AgentRuntime,
    pub settings: Arc<Mutex<AiSettings>>,
    pub shots_dir: std::path::PathBuf,
    pub token: String,
    /// 每个 stdio MCP 进程独立；HTTP 直连测试可使用固定值。
    pub client_id: String,
    /// 任务级授权；文件落盘，缺省时由宿主注入内存实现。
    pub grants: Arc<dyn GrantStore>,
    /// L1 窗口 / L2 Seat 执行面；未接线时对应目标明确失败。
    pub router: TargetRouter,
    /// 当前执行面；可通过 `app/target/set` 切换，默认前台。
    pub target: Arc<Mutex<ExecutionTarget>>,
    /// 目标/元素句柄签发器；MCP 与本地 UI 共用。
    pub handles: Arc<super::handles::HandleIssuer>,
    /// Seat 租约；多智能体排队。
    pub leases: Arc<super::lease::LeaseManager>,
}
pub struct LocalBridge {
    pub port: u16,
    pub token: String,
}

/// 启动回环 HTTP 服务。返回端口；Token 由调用方持久化到当前用户配置目录。
pub fn start_http(state: BridgeState) -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    tauri::async_runtime::spawn(async move {
        loop {
            match listener.accept() {
                Ok((stream, addr)) => {
                    if !addr.ip().is_loopback() {
                        continue;
                    }
                    let state = state.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = handle_connection(stream, state).await;
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(_) => break,
            }
        }
    });
    Ok(port)
}

async fn handle_connection(stream: std::net::TcpStream, state: BridgeState) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut stream = tokio::net::TcpStream::from_std(stream).map_err(|e| e.to_string())?;
    let mut raw = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .map_err(|_| "读取本地桥请求超时".to_string())?
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("本地桥连接提前关闭".into());
        }
        raw.extend_from_slice(&tmp[..n]);
        if raw.len() > 1_048_576 {
            return Err("本地桥请求超过 1 MiB".into());
        }
        if let Some(pos) = find_bytes(&raw, b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let req = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = req.lines();
    let request_line = lines.next().unwrap_or("");
    let mut authorized = false;
    let mut host_ok = false;
    let mut content_len = 0usize;
    let mut client_id = None;
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("authorization")
                && v.trim() == format!("Bearer {}", state.token)
            {
                authorized = true;
            }
            if k.eq_ignore_ascii_case("host") {
                host_ok = v.trim().starts_with("127.0.0.1:") || v.trim().starts_with("localhost:");
            }
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
            if k.eq_ignore_ascii_case("x-rebleach-client") {
                let id = v.trim();
                if id.len() >= 8
                    && id.len() <= 64
                    && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                {
                    client_id = Some(id.to_string());
                }
            }
        }
    }
    let status;
    let body;
    if !host_ok || !authorized {
        status = "403 Forbidden";
        body = json!({ "error": "forbidden" }).to_string();
    } else if request_line.starts_with("GET /health") {
        status = "200 OK";
        body = json!({ "ok": true, "device": state.session.peer_id() }).to_string();
    } else if request_line.starts_with("POST /rpc") {
        if content_len == 0 || content_len > 1_000_000 {
            return Err("无效的 Content-Length".into());
        }
        while raw.len() < header_end + content_len {
            let need = (header_end + content_len - raw.len()).min(tmp.len());
            let n = stream
                .read(&mut tmp[..need])
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("请求体不完整".into());
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        let body_bytes = &raw[header_end..header_end + content_len];
        let value: Value = serde_json::from_slice(body_bytes).map_err(|e| e.to_string())?;
        let id = value.get("id").cloned().unwrap_or(Value::Null);
        let method = value.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        let mut scoped_state = state.clone();
        if let Some(id) = client_id {
            scoped_state.client_id = id;
        }
        let result = rpc_call(&scoped_state, method, params).await;
        let response = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(message) => json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32000, "message": message }
            }),
        };
        status = "200 OK";
        body = response.to_string();
    } else {
        status = "404 Not Found";
        body = json!({ "error": "not found" }).to_string();
    }
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn rpc_call(state: &BridgeState, method: &str, params: Value) -> Result<Value, String> {
    let result = rpc_call_inner(state, method, params).await;
    // 句柄/租约事件由工具层与 RPC 层共同产生，统一在这里进审计链。
    for event in state.handles.drain_audit() {
        state.runtime.push_event("mcp-external", "handle", event);
    }
    for event in state.leases.drain_events() {
        state.runtime.push_event("mcp-external", "lease", event);
    }
    result
}

async fn rpc_call_inner(state: &BridgeState, method: &str, params: Value) -> Result<Value, String> {
    match method {
        "mcp/tools/list" => {
            let tools = Tools::schemas()
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|tool| {
                    let f = tool.get("function")?;
                    Some(json!({
                        "name": f.get("name")?,
                        "description": f.get("description").cloned().unwrap_or(Value::Null),
                        "inputSchema": f.get("parameters").cloned().unwrap_or_else(|| json!({"type":"object"}))
                    }))
                })
                .collect::<Vec<_>>();
            Ok(json!({ "tools": tools }))
        }
        "mcp/tools/meta" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("缺少 name")?;
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let risk = Tools::risk(name, &args);
            let summary = super::tools::action_summary(name, &args);
            let settings = state.settings.lock().clone();
            let risk_enum = super::policy::Risk::parse(risk).unwrap_or(super::policy::Risk::High);
            let requires_approval =
                super::policy::should_confirm(settings.permission_mode, risk_enum);
            let task_id = format!("mcp-{}", state.client_id);
            let target = state.target.lock().clone();
            let grant_error = state.grants.get(&task_id).and_then(|grant| {
                grant
                    .check(name, risk_enum, &target, super::now_ms())
                    .err()
                    .map(|err| err.to_string())
            });
            Ok(json!({
                "risk": risk,
                "summary": summary,
                "requires_approval": requires_approval,
                "grant_error": grant_error,
            }))
        }
        "mcp/tools/deny" => {
            let name = params
                .get("tool")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let task_id = format!("mcp-{}", state.client_id);
            state.runtime.push_event(
                &task_id,
                "approval_decision",
                json!({
                    "tool": name,
                    "approved": false,
                    "source": "mcp-mrtr",
                    "reason": params.get("reason").and_then(|v| v.as_str()).unwrap_or("declined"),
                }),
            );
            Ok(json!({ "recorded": true }))
        }
        "mcp/tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("缺少 name")?;
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let approved = params
                .get("approved")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let settings = state.settings.lock().clone();
            let task_id = format!("mcp-{}", state.client_id);
            let ctx = ToolContext {
                session: state.session.clone(),
                runtime: state.runtime.clone(),
                task: None,
                external_task_id: Some(task_id.clone()),
                settings,
                shots_dir: state.shots_dir.clone(),
                target: state.target.lock().clone(),
                router: state.router.clone(),
                grant: state.grants.get(&task_id),
                approval: if approved {
                    ApprovalMode::Preapproved
                } else {
                    ApprovalMode::Runtime
                },
                handles: state.handles.clone(),
                leases: state.leases.clone(),
                target_slot: Some(state.target.clone()),
                client_id: state.client_id.clone(),
            };
            state.runtime.push_event(
                &task_id,
                "tool_call",
                json!({
                    "tool": name,
                    "target": ctx.target,
                    "args": super::redacted_args(name, args.clone()),
                    "source": "mcp",
                }),
            );
            if approved {
                state.runtime.push_event(
                    &task_id,
                    "approval_decision",
                    json!({ "tool": name, "approved": true, "source": "mcp-mrtr" }),
                );
            }
            let result = match Tools::call(&ctx, name, args).await {
                Ok(v) => v,
                Err(e) => {
                    state.runtime.push_event(
                        &task_id,
                        "tool_result",
                        json!({ "tool": name, "is_error": true, "error": e }),
                    );
                    return Ok(json!({
                        "content": [{ "type": "text", "text": e }],
                        "isError": true
                    }));
                }
            };
            state.runtime.push_event(
                &task_id,
                "tool_result",
                json!({
                    "tool": name,
                    "is_error": false,
                    "result": compact_tool_result(&result),
                }),
            );
            if name == "rb_screenshot" {
                let b64 = result
                    .get("image_base64")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mut meta = result.clone();
                if let Some(obj) = meta.as_object_mut() {
                    obj.remove("image_base64");
                }
                Ok(json!({
                    "content": [
                        { "type": "text", "text": serde_json::to_string_pretty(&meta).unwrap_or_default() },
                        { "type": "image", "data": b64, "mimeType": "image/jpeg" }
                    ],
                    "structuredContent": meta,
                    "isError": false
                }))
            } else {
                Ok(json!({
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&result).unwrap_or_default() }],
                    "structuredContent": result,
                    "isError": false
                }))
            }
        }
        "app/grant/set" => {
            let raw = params.get("grant").cloned().unwrap_or(params);
            let mut grant: super::grant::TaskGrant =
                serde_json::from_value(raw).map_err(|e| format!("grant 参数无效: {e}"))?;
            if grant.task_id.trim().is_empty() {
                return Err("grant.task_id 不能为空".into());
            }
            if grant.client_id.is_none() {
                grant.client_id = Some(state.client_id.clone());
            }
            state.grants.put(grant.clone());
            Ok(json!({ "grant": grant }))
        }
        "app/grant/get" => {
            let task_id = params
                .get("task_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("mcp-{}", state.client_id));
            let grant = state
                .grants
                .get(&task_id)
                .map(|grant| grant.as_ref().clone());
            Ok(json!({ "grant": grant }))
        }
        "app/grant/clear" => {
            let task_id = params
                .get("task_id")
                .and_then(|v| v.as_str())
                .ok_or("缺少 task_id")?;
            Ok(json!({ "revoked": state.grants.revoke(task_id) }))
        }
        "app/grant/list" => Ok(json!({ "grants": state.grants.snapshot() })),
        "app/target/set" => {
            // 句柄优先；裸 target 仅在兼容开关打开时允许非前台目标。
            if let Some(raw) = params.get("handle").and_then(|v| v.as_str()) {
                let claims = state
                    .handles
                    .resolve(raw, &state.client_id)
                    .map_err(|e| e.to_string())?;
                let target: ExecutionTarget = super::target_from_handle_meta(&claims)?;
                *state.target.lock() = target.clone();
                return Ok(json!({ "target": target, "handle_id": claims.id }));
            }
            let raw = params.get("target").cloned().unwrap_or(params);
            let target: ExecutionTarget =
                serde_json::from_value(raw).map_err(|e| format!("target 参数无效: {e}"))?;
            if !target.is_foreground() && !state.handles.legacy_allowed() {
                return Err(
                    "不再接受裸 hwnd / seat id 设置目标；请先调用 app/handles/issue 获取句柄，\
                     或设置 REBLEACH_AI_ALLOW_RAW_TARGET=1 做排障"
                        .into(),
                );
            }
            *state.target.lock() = target.clone();
            Ok(json!({ "target": target }))
        }
        "app/target/get" => {
            let seat_id = state.router.seat_id();
            Ok(json!({
                "target": state.target.lock().clone(),
                "seat": state.router.seat_status(),
                "lease": seat_id.map(|id| state.leases.status(&id)),
                "handles": state.handles.stats(),
                "legacy_raw_target": state.handles.legacy_allowed(),
                "window_wired": state.router.window_wired(),
            }))
        }
        "app/handles/issue" => {
            let kind = params
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("target");
            let kind = super::handles::HandleKind::parse(kind)
                .ok_or("kind 必须是 target / seat / element")?;
            let meta = params
                .get("meta")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let label = params
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("manual");
            let ttl = params
                .get("ttl_ms")
                .and_then(|v| v.as_i64())
                .map(|ms| std::time::Duration::from_millis(ms.max(1) as u64));
            let issued = state
                .handles
                .issue(&state.client_id, kind, meta, label, ttl)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "handle": issued.token,
                "id": issued.id,
                "kind": kind.as_str(),
                "expires_at_ms": issued.expires_at_ms,
            }))
        }
        "app/handles/revoke" => {
            if let Some(subject) = params.get("subject").and_then(|v| v.as_str()) {
                return Ok(json!({ "revoked": state.handles.revoke_subject(subject) }));
            }
            let id = params
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or("缺少 id 或 subject")?;
            Ok(json!({ "revoked": state.handles.revoke(id) as u8 }))
        }
        "app/handles/list" => {
            let subject = params
                .get("subject")
                .and_then(|v| v.as_str())
                .unwrap_or(&state.client_id);
            Ok(json!({
                "handles": state.handles.list(subject),
                "stats": state.handles.stats(),
            }))
        }
        "app/lease/status" => {
            let seat_id = state
                .router
                .seat_id()
                .ok_or("后台 Seat 尚未接线（L2 SeatSession 未注入）")?;
            Ok(json!({ "status": state.leases.status(&seat_id) }))
        }
        "app/lease/release" => {
            let released = state.leases.release_owner(&state.client_id);
            Ok(json!({ "released": released }))
        }
        "app/seat/status" => Ok(json!({
            "seat": state.router.seat_status(),
            "window_wired": state.router.window_wired(),
        })),
        "app/approvals/list" => Ok(json!({ "approvals": state.runtime.pending_approvals() })),
        "app/approvals/decide" => {
            let decision: super::ApprovalDecision =
                serde_json::from_value(params).map_err(|e| e.to_string())?;
            state.runtime.decide(decision)?;
            Ok(json!({ "ok": true }))
        }
        "app/stop" => {
            state.runtime.stop_task();
            let released = state.leases.release_owner(&state.client_id);
            let revoked = state.handles.revoke_subject(&state.client_id);
            Ok(json!({ "ok": true, "leases_released": released, "handles_revoked": revoked }))
        }
        _ => Err(format!("未知 RPC 方法: {method}")),
    }
}

/// 标准 MCP stdio 入口。实现已迁移到 `ai::mcp`（rmcp 2026-07-28）。
pub fn run_stdio(port: u16, token: &str) -> Result<(), String> {
    super::mcp::run_stdio(port, token)
}

/// 供 rmcp server（独立 stdio 进程）调用运行中的主控端回环 RPC。
pub async fn remote_rpc_async(
    port: u16,
    token: &str,
    client_id: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(format!("http://127.0.0.1:{port}/rpc"))
        .bearer_auth(token)
        .header("X-Rebleach-Client", client_id)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params
        }))
        .send()
        .await
        .map_err(|_| {
            "无法连接正在运行的 Rebleach 主控端，请先打开主控端并连接被控设备".to_string()
        })?;
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if let Some(error) = v.get("error") {
        return Err(error
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("MCP 调用失败")
            .into());
    }
    v.get("result").cloned().ok_or("主控端返回为空".into())
}

/// 审计里不记录截图/大输出，只记录可判断结果的摘要。
fn compact_tool_result(result: &Value) -> Value {
    let mut compact = result.clone();
    if let Some(obj) = compact.as_object_mut() {
        obj.remove("image_base64");
        if let Some(text) = obj.get("output").and_then(|v| v.as_str()) {
            let short: String = text.chars().take(300).collect();
            obj.insert("output".into(), json!(short));
        }
    }
    let text = compact.to_string();
    if text.chars().count() > 1200 {
        json!({ "truncated": true, "preview": text.chars().take(1200).collect::<String>() })
    } else {
        compact
    }
}

pub fn read_or_create_token() -> Result<String, String> {
    let path = crate::ctlcfg::config_dir()?.join("agent-bridge-token");
    if let Ok(token) = std::fs::read_to_string(&path) {
        let token = token.trim().to_string();
        if token.len() >= 32 {
            return Ok(token);
        }
    }
    let token =
        uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string();
    std::fs::write(&path, &token).map_err(|e| e.to_string())?;
    Ok(token)
}

pub fn read_port() -> Option<u16> {
    let path = crate::ctlcfg::config_dir().ok()?.join("agent-bridge-port");
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub fn write_port(port: u16) -> Result<(), String> {
    let path = crate::ctlcfg::config_dir()?.join("agent-bridge-port");
    std::fs::write(path, port.to_string()).map_err(|e| e.to_string())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
