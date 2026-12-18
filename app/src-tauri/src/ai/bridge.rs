// 本机 MCP 桥：stdio 适配器通过 127.0.0.1 调用正在运行的主控端。
// 不在 stdio 进程里建立第二条 WebRTC 会话。

use std::io::{BufRead, Write};
use std::net::TcpListener;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};

use super::tools::{AgentSession, Tools};
use super::{AgentRuntime, AiSettings, ToolContext};

#[derive(Clone)]
pub struct BridgeState {
    pub session: Arc<dyn AgentSession>,
    pub runtime: AgentRuntime,
    pub settings: Arc<Mutex<AiSettings>>,
    pub shots_dir: std::path::PathBuf,
    pub token: String,
    /// 每个 stdio MCP 进程独立；HTTP 直连测试可使用固定值。
    pub client_id: String,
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
                if id.len() >= 8 && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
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
            let n = stream.read(&mut tmp[..need]).await.map_err(|e| e.to_string())?;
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
    stream.write_all(response.as_bytes()).await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn rpc_call(state: &BridgeState, method: &str, params: Value) -> Result<Value, String> {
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
        "mcp/tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).ok_or("缺少 name")?;
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let settings = state.settings.lock().clone();
            let ctx = ToolContext {
                session: state.session.clone(),
                runtime: state.runtime.clone(),
                task: None,
                external_task_id: Some(format!("mcp-{}", state.client_id)),
                settings,
                shots_dir: state.shots_dir.clone(),
            };
            let result = match Tools::call(&ctx, name, args).await {
                Ok(v) => v,
                Err(e) => {
                    return Ok(json!({
                        "content": [{ "type": "text", "text": e }],
                        "isError": true
                    }));
                }
            };
            if matches!(name, "rb_screenshot" | "rb_observe") {
                let b64 = result.get("image_base64").and_then(|v| v.as_str()).unwrap_or("");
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
        "app/approvals/list" => Ok(json!({ "approvals": state.runtime.pending_approvals() })),
        "app/approvals/decide" => {
            let decision: super::ApprovalDecision =
                serde_json::from_value(params).map_err(|e| e.to_string())?;
            state.runtime.decide(decision)?;
            Ok(json!({ "ok": true }))
        }
        "app/stop" => {
            state.runtime.stop_task();
            Ok(json!({ "ok": true }))
        }
        _ => Err(format!("未知 RPC 方法: {method}")),
    }
}

/// 标准 MCP stdio 入口。每行一个 JSON-RPC 消息（MCP 当前使用换行分隔 JSON）。
pub fn run_stdio(port: u16, token: &str) -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()
        .map_err(|e| e.to_string())?;
    let client_id = uuid::Uuid::new_v4().simple().to_string();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(stdout, "{}", json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":e.to_string()}}));
                let _ = stdout.flush();
                continue;
            }
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        // 通知和响应都不需要回复；只有带 id 的请求才生成响应。
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();
        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "rebleach-controller", "version": env!("CARGO_PKG_VERSION") }
                }
            }),
            "ping" => json!({"jsonrpc":"2.0","id":id,"result":{}}),
            "tools/list" => {
                match remote_rpc(&client, port, token, &client_id, "mcp/tools/list", Value::Null) {
                    Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
                    Err(e) => error_response(id, e),
                }
            }
            "tools/call" => {
                let params = req.get("params").cloned().unwrap_or(Value::Null);
                match remote_rpc(&client, port, token, &client_id, "mcp/tools/call", params) {
                    Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
                    Err(e) => error_response(id, e),
                }
            }
            _ => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("不支持的方法: {method}")}}),
        };
        writeln!(stdout, "{response}").map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn error_response(id: Value, message: String) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":message}})
}

fn remote_rpc(
    client: &reqwest::blocking::Client,
    port: u16,
    token: &str,
    client_id: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let resp = client
        .post(format!("http://127.0.0.1:{port}/rpc"))
        .bearer_auth(token)
        .header("X-Rebleach-Client", client_id)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params
        }))
        .send()
        .map_err(|_| "无法连接正在运行的 Rebleach 主控端，请先打开主控端并连接被控设备".to_string())?;
    let v: Value = resp.json().map_err(|e| e.to_string())?;
    if let Some(error) = v.get("error") {
        return Err(error.get("message").and_then(|m| m.as_str()).unwrap_or("MCP 调用失败").into());
    }
    v.get("result").cloned().ok_or("主控端返回为空".into())
}

pub fn read_or_create_token() -> Result<String, String> {
    let path = crate::ctlcfg::config_dir()?.join("agent-bridge-token");
    if let Ok(token) = std::fs::read_to_string(&path) {
        let token = token.trim().to_string();
        if token.len() >= 32 {
            return Ok(token);
        }
    }
    let token = uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string();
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
