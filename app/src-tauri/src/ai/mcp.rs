//! MCP stdio server（rmcp / MCP 2026-07-28）。
//!
//! 设计要点：
//! - stdio 进程不建立第二条 WebRTC 会话，只通过回环 `/rpc` 调用运行中的主控端；
//! - `tools/list` 直接使用本地静态 schema，主控端未启动时也能列出工具；
//! - 高危工具在客户端支持 MRTR（2026-07-28 + elicitation）时返回 `input_required`，
//!   由 MCP 客户端弹窗审批；批准后带 `requestState` 重试，执行时标记为 preapproved；
//! - 不支持 MRTR 的旧客户端回退到现有控制器审批 UI（保持兼容）；
//! - 目标/元素/Seat 句柄由主控端签发（stdio 进程不持有签名密钥），这里只透传与返回。

use std::borrow::Cow;
use std::sync::Arc;

use rmcp::model::*;
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::io::stdio;
use rmcp::{ServerHandler, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::bridge;
use super::tools::Tools;

#[derive(Clone)]
struct RebleachMcpServer {
    port: u16,
    token: String,
    client_id: String,
    codec: RequestStateCodec,
}

#[derive(Debug, Serialize, Deserialize)]
struct ApprovalState {
    tool: String,
    args_hash: String,
    risk: String,
    summary: String,
}

impl RebleachMcpServer {
    fn new(port: u16, token: &str) -> Result<Self, String> {
        let codec = RequestStateCodec::try_new(token.as_bytes().to_vec())
            .map_err(|e| format!("初始化 MCP requestState 失败: {e}"))?;
        Ok(Self {
            port,
            token: token.to_string(),
            client_id: uuid::Uuid::new_v4().simple().to_string(),
            codec,
        })
    }

    async fn remote(&self, method: &str, params: Value) -> Result<Value, String> {
        bridge::remote_rpc_async(self.port, &self.token, &self.client_id, method, params).await
    }

    async fn tool_meta(&self, name: &str, args: &Value) -> ToolMeta {
        let remote = self
            .remote("mcp/tools/meta", json!({ "name": name, "arguments": args }))
            .await;
        if let Ok(value) = remote {
            return ToolMeta {
                risk: value
                    .get("risk")
                    .and_then(Value::as_str)
                    .unwrap_or("high")
                    .to_string(),
                summary: value
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_string(),
                requires_approval: value
                    .get("requires_approval")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                grant_error: value
                    .get("grant_error")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
        }
        // 主控端不可达时保守处理：高危必须审批，并给出明确 summary。
        let risk = Tools::risk(name, args).to_string();
        ToolMeta {
            summary: super::tools::action_summary(name, args),
            requires_approval: risk != "read",
            risk,
            grant_error: None,
        }
    }

    async fn call_remote(
        &self,
        name: &str,
        args: Value,
        approved: bool,
    ) -> Result<CallToolResult, String> {
        let value = self
            .remote(
                "mcp/tools/call",
                json!({ "name": name, "arguments": args, "approved": approved }),
            )
            .await?;
        Ok(call_result_from_value(&value))
    }

    fn open_state(&self, sealed: &str) -> Result<ApprovalState, ErrorData> {
        self.codec
            .open_json(sealed)
            .map_err(|_| ErrorData::invalid_params("requestState 无效或被篡改", None))
    }
}

struct ToolMeta {
    risk: String,
    summary: String,
    requires_approval: bool,
    grant_error: Option<String>,
}

/// 对外宣告的协议版本白名单：只列我们实际验证过的版本。
pub fn supported_versions() -> Vec<ProtocolVersion> {
    vec![
        ProtocolVersion::V_2026_07_28,
        ProtocolVersion::V_2025_11_25,
    ]
}

impl ServerHandler for RebleachMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        // MRTR 只在 2026-07-28+ 生效；旧客户端由 SDK 处理版本回退。
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        info.server_info = Implementation::new("rebleach-controller", env!("CARGO_PKG_VERSION"));
        info
    }

    /// 显式收窄协商版本：2026-07-28（无状态核心 + MRTR）与 2025-11-25（旧客户端）。
    ///
    /// `server/discover` 由 rmcp 依据本列表与 `get_info()` 代答（见
    /// `rmcp::handler::server::ServerHandler::discover` 默认实现），因此这里不重复实现；
    /// 缩小列表是为了避免向客户端宣告我们未验证过的中间版本。
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(supported_versions())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools_from_schemas()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        let args = request
            .arguments
            .clone()
            .map(Value::Object)
            .unwrap_or_else(|| json!({}));

        // 第二轮：验证 sealed state，读取用户审批结果后执行。
        if let Some(sealed) = request.request_state.as_deref() {
            let state = self.open_state(sealed)?;
            if state.tool != name {
                return Err(ErrorData::invalid_params(
                    "requestState 与当前工具不匹配",
                    None,
                ));
            }
            if state.args_hash != args_hash(&args) {
                return Err(ErrorData::invalid_params(
                    "requestState 与当前参数不匹配，请重新发起调用",
                    None,
                ));
            }
            if !approval_from_responses(&name, request.input_responses.as_ref())? {
                let _ = self
                    .remote(
                        "mcp/tools/deny",
                        json!({ "tool": name, "reason": "user_declined" }),
                    )
                    .await;
                return Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                    ContentBlock::text(format!(
                        "用户未批准该操作（风险 {}）：{}，工具未执行。",
                        state.risk, state.summary
                    )),
                ])));
            }
            let result = self
                .call_remote(&name, args, true)
                .await
                .map_err(|e| ErrorData::internal_error(e, None))?;
            return Ok(CallToolResponse::Complete(result));
        }

        let meta = self.tool_meta(&name, &args).await;
        if let Some(error) = meta.grant_error {
            return Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                ContentBlock::text(error),
            ])));
        }
        if meta.requires_approval && supports_mrtr(&context) {
            let state = ApprovalState {
                tool: name.clone(),
                args_hash: args_hash(&args),
                risk: meta.risk.clone(),
                summary: meta.summary.clone(),
            };
            let sealed = self
                .codec
                .seal_json(&state)
                .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            let schema = ElicitationSchema::builder()
                .required_bool("approve")
                .build()
                .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            let mut input_requests = InputRequests::new();
            input_requests.insert(
                "approval".into(),
                InputRequest::Elicitation(ElicitRequest::new(
                    ElicitRequestParams::FormElicitationParams {
                        meta: None,
                        message: format!(
                            "Rebleach 智能体请求执行 {}（风险 {}）：{}。是否批准？",
                            name, meta.risk, meta.summary
                        ),
                        requested_schema: schema,
                    },
                )),
            );
            return Ok(InputRequiredResult::new(Some(input_requests), Some(sealed)).into());
        }

        // 旧客户端或低风险动作：走现有控制器审批（如设置要求）。
        let result = self
            .call_remote(&name, args, false)
            .await
            .map_err(|e| ErrorData::internal_error(e, None))?;
        Ok(CallToolResponse::Complete(result))
    }
}

fn supports_mrtr(context: &RequestContext<RoleServer>) -> bool {
    let version_ok = context
        .protocol_version()
        .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28);
    let elicitation_ok = context
        .client_capabilities()
        .map(|caps| caps.elicitation.is_some())
        .unwrap_or(false);
    version_ok && elicitation_ok
}

fn approval_from_responses(
    tool: &str,
    responses: Option<&InputResponses>,
) -> Result<bool, ErrorData> {
    let response = responses
        .and_then(|responses| responses.get("approval"))
        .ok_or_else(|| ErrorData::invalid_params("缺少 approval elicitation 响应", None))?;
    let result: ElicitResult = serde_json::from_value(response.clone())
        .map_err(|_| ErrorData::invalid_params("approval elicitation 响应格式无效", None))?;
    match result.action {
        ElicitationAction::Accept => Ok(result
            .content
            .as_ref()
            .and_then(|content| content.get("approve"))
            .and_then(Value::as_bool)
            .unwrap_or(true)),
        ElicitationAction::Decline | ElicitationAction::Cancel => Ok(false),
        _ => Err(ErrorData::invalid_params(
            format!("不支持的 elicitation action（工具 {tool}）"),
            None,
        )),
    }
}

fn args_hash(args: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(args).unwrap_or_default());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn tools_from_schemas() -> Vec<Tool> {
    Tools::schemas()
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|tool| {
            let function = tool.get("function")?;
            let name = function.get("name")?.as_str()?.to_string();
            let description = function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let schema = function
                .get("parameters")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Some(Tool::new(name, description, Arc::new(schema)))
        })
        .collect()
}

fn call_result_from_value(value: &Value) -> CallToolResult {
    let content: Vec<ContentBlock> = value
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match item.get("type").and_then(Value::as_str) {
                    Some("text") => item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(ContentBlock::text),
                    Some("image") => {
                        let data = item.get("data").and_then(Value::as_str)?;
                        let mime = item
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("image/jpeg");
                        Some(ContentBlock::image(data, mime))
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_else(|| vec![ContentBlock::text(value.to_string())]);
    if value
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    }
}

/// `--mcp-stdio` 入口：阻塞运行 rmcp stdio server。
pub fn run_stdio(port: u16, token: &str) -> Result<(), String> {
    let server = RebleachMcpServer::new(port, token)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        let service = server
            .serve(stdio())
            .await
            .map_err(|e| format!("启动 MCP stdio server 失败: {e}"))?;
        service
            .waiting()
            .await
            .map_err(|e| format!("MCP stdio server 退出异常: {e}"))?;
        Ok::<(), String>(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_conversion_keeps_all_tools() {
        let schemas = Tools::schemas();
        let expected = schemas.as_array().unwrap().len();
        let tools = tools_from_schemas();
        assert_eq!(tools.len(), expected);
        assert!(tools.iter().any(|tool| tool.name.as_ref() == "rb_target"));
        assert!(
            tools
                .iter()
                .any(|tool| tool.name.as_ref() == "rb_seat_observe")
        );
    }

    #[test]
    fn text_and_image_results_are_preserved() {
        let value = json!({
            "content": [
                { "type": "text", "text": "ok" },
                { "type": "image", "data": "aGVsbG8=", "mimeType": "image/jpeg" }
            ],
            "isError": false
        });
        let result = call_result_from_value(&value);
        assert_eq!(result.content.len(), 2);
        assert_eq!(result.is_error, Some(false));
    }

    #[test]
    fn approval_response_parses_accept_and_decline() {
        let accept = json!({
            "action": "accept",
            "content": { "approve": true }
        });
        let responses = InputResponses::from([("approval".to_string(), accept)]);
        assert!(approval_from_responses("rb_click", Some(&responses)).unwrap());

        let decline = json!({ "action": "decline" });
        let responses = InputResponses::from([("approval".to_string(), decline)]);
        assert!(!approval_from_responses("rb_click", Some(&responses)).unwrap());
    }

    #[test]
    fn approval_response_missing_is_invalid() {
        assert!(approval_from_responses("rb_click", None).is_err());
    }

    #[test]
    fn advertised_protocol_versions_are_explicit() {
        let versions = supported_versions();
        assert_eq!(versions.len(), 2);
        assert!(versions.contains(&ProtocolVersion::V_2026_07_28));
        assert!(versions.contains(&ProtocolVersion::V_2025_11_25));
        // `server/discover` 由 rmcp 依据该列表代答；这里锁定列表内容，
        // 防止将来顺手把未验证的版本加进来。
        assert!(!versions.contains(&ProtocolVersion::V_2025_06_18));
    }

    #[test]
    fn request_state_roundtrip_detects_tamper() {
        let codec =
            RequestStateCodec::try_new(b"0123456789abcdef0123456789abcdef".to_vec()).unwrap();
        let state = ApprovalState {
            tool: "rb_click".into(),
            args_hash: args_hash(&json!({"x":1,"y":2})),
            risk: "normal".into(),
            summary: "点击".into(),
        };
        let sealed = codec.seal_json(&state).unwrap();
        let opened: ApprovalState = codec.open_json(&sealed).unwrap();
        assert_eq!(opened.tool, "rb_click");
        assert_eq!(opened.args_hash, args_hash(&json!({"x":1,"y":2})));
        let tampered: Result<ApprovalState, _> = codec.open_json(&format!("{sealed}x"));
        assert!(tampered.is_err());
    }
}
