// OpenAI 兼容 Chat Completions 工具循环。
// 截图以 image_url data URI 发送；API Key 仅从本机设置进入请求头。

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::tools::Tools;
use super::{AgentRuntime, AiSettings, TaskControl, ToolContext};

const SYSTEM_PROMPT: &str = r#"你是 Rebleach 主控端里的远程操作助手。你可以观察并操作一台 Windows 被控电脑。
规则：
1. 每次点击、输入或滚动前，必须已有当前截图及对应坐标；不要猜测坐标。
2. 动作后界面可能需要加载，先等待或重新截图，再决定下一步。
3. 不要连续重复同一个无效动作。找不到目标时可以滚动、返回、使用快捷键，或请用户协助。
4. 遇到登录、验证码、付款、隐私授权、UAC、锁屏或其他无法安全处理的界面，停止操作并明确请求人工处理。
5. 下载、安装、删除、修改系统配置等任务要谨慎；未看到结果前不能声称已经成功。
6. 任务完成或无法继续时调用 rb_done，说明实际完成了什么、哪些结果尚未验证。
7. 尽量用最少步骤完成任务。命令行能可靠完成的查询优先使用 rb_exec。
8. 启动浏览器等程序时，优先请求用户确认后执行 `start "" msedge` 或 `start "" chrome`；不要靠 Win 键和猜测的开始菜单坐标。程序启动后等待并重新截图。
9. rb_click/rb_move 的坐标必须来自最近一次 rb_screenshot 的图片像素，而不是远程物理分辨率；工具会自动换算。切换显示器后旧坐标立即失效。
10. rb_exec 在独立 cmd 中执行，环境变量和当前目录不会跨调用保留；不要用它进行交互式安装或等待另一个长期进程。
"#;

pub struct ModelRunner {
    pub settings: AiSettings,
    pub client: reqwest::Client,
}

impl ModelRunner {
    pub fn new(settings: AiSettings) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(180))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { settings, client })
    }

    pub async fn run(
        &self,
        runtime: AgentRuntime,
        session: Arc<dyn super::tools::AgentSession>,
        task: TaskControl,
        goal: String,
        shots_dir: std::path::PathBuf,
        emit: impl Fn(Value) + Send + Sync,
    ) -> Result<String, String> {
        if self.settings.base_url.trim().is_empty() || self.settings.model.trim().is_empty() {
            return Err("请先在智能体设置中填写 Base URL 和模型名称".into());
        }
        runtime.push_event(&task.id, "task_started", json!({ "goal": goal }));
        emit(json!({ "kind": "task_started", "task_id": task.id, "goal": goal }));

        let ctx = ToolContext {
            session,
            runtime: runtime.clone(),
            task: Some(task.clone()),
            external_task_id: None,
            settings: self.settings.clone(),
            shots_dir,
            target: super::target::ExecutionTarget::Foreground,
            router: super::target::TargetRouter::default(),
            grant: None,
            approval: super::ApprovalMode::Runtime,
            handles: std::sync::Arc::new(super::handles::HandleIssuer::new()),
            leases: std::sync::Arc::new(super::lease::LeaseManager::default()),
            target_slot: None,
            client_id: "builtin-agent".into(),
        };

        let mut messages = vec![
            json!({ "role": "system", "content": SYSTEM_PROMPT }),
            json!({ "role": "user", "content": goal }),
        ];
        let max_steps = super::policy::max_steps(self.settings.max_steps);
        let task_deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);
        let mut final_summary = String::new();

        for step in 0..max_steps {
            if runtime.is_cancelled(&task) {
                return Err("任务已停止".into());
            }
            if tokio::time::Instant::now() >= task_deadline {
                return Err("任务超过 15 分钟总时限，已停止；请检查界面后拆分任务".into());
            }
            prune_old_images(&mut messages, 1);
            runtime.push_event(&task.id, "model_request", json!({ "step": step + 1 }));
            let mut cancel_rx = task.cancel.subscribe();
            let response = tokio::select! {
                result = self.chat(&messages) => result?,
                _ = cancel_rx.changed() => return Err("任务已停止".into()),
            };
            let choice = response
                .get("choices")
                .and_then(|v| v.get(0))
                .ok_or("模型响应缺少 choices")?;
            let message = choice.get("message").cloned().unwrap_or(json!({}));
            let content = message.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if !content.trim().is_empty() {
                emit(json!({ "kind": "assistant", "text": content, "step": step + 1 }));
                runtime.push_event(&task.id, "assistant", json!({ "text": content }));
            }
            if let Some(calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
                messages.push(message.clone());
                let mut visual_messages = Vec::new();
                for call in calls {
                    if runtime.is_cancelled(&task) {
                        return Err("任务已停止".into());
                    }
                    let id = call.get("id").and_then(|v| v.as_str()).unwrap_or("call");
                    let function = call.get("function").cloned().unwrap_or(json!({}));
                    let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let args_raw = function.get("arguments").and_then(|v| v.as_str()).unwrap_or("{}");
                    let args: Value = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
                    emit(json!({
                        "kind": "tool_call", "name": name,
                        "args": &args,
                        "step": step + 1
                    }));
                    runtime.push_event(&task.id, "tool_call", json!({
                        "name": name, "args": super::redacted_args(name, args.clone())
                    }));
                    let tool_future = Tools::call(&ctx, name, args.clone());
                    let result = if runtime.is_cancelled(&task) {
                        Err("任务已停止".into())
                    } else {
                        let mut cancel_rx = task.cancel.subscribe();
                        tokio::pin!(tool_future);
                        tokio::select! {
                            r = &mut tool_future => r,
                            _ = cancel_rx.changed() => {
                                if *cancel_rx.borrow() {
                                    Err("任务已停止，后续步骤不再执行".into())
                                } else {
                                    tool_future.await
                                }
                            }
                        }
                    };
                    let (result_value, ok) = match result {
                        Ok(v) => (v, true),
                        Err(e) => (json!({ "error": e }), false),
                    };
                    emit(json!({
                        "kind": "tool_result", "name": name, "ok": ok,
                        "result": compact_result(name, &result_value),
                        "step": step + 1
                    }));
                    runtime.push_event(&task.id, "tool_result", json!({
                        "name": name,
                        "ok": ok,
                        "result": compact_result(name, &result_value)
                    }));

                    if name == "rb_done" && ok {
                        final_summary = result_value
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .unwrap_or("任务结束")
                            .to_string();
                        let _ = id;
                        return Ok(final_summary);
                    }

                    // 截图作为独立的视觉消息附上，工具文本只保留路径和尺寸，
                    // 避免某些模型对超长 base64 工具结果处理不稳定。
                    if name == "rb_screenshot" && ok && self.settings.vision && self.settings.send_screenshots {
                        if let Some(b64) = result_value.get("image_base64").and_then(|v| v.as_str()) {
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": id,
                                "content": serde_json::to_string(&json!({
                                    "path": result_value.get("path"),
                                    "width": result_value.get("width"),
                                    "height": result_value.get("height"),
                                    "remote_width": result_value.get("remote_width"),
                                    "remote_height": result_value.get("remote_height"),
                                    "note": "截图将在本组所有 tool 响应之后以 user 消息提供。"
                                })).unwrap_or_default()
                            }));
                            visual_messages.push(json!({
                                "role": "user",
                                "content": [
                                    { "type": "text", "text": "这是 rb_screenshot 返回的当前被控端画面，请按图片尺寸规划下一步。" },
                                    { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{b64}") } }
                                ]
                            }));
                            continue;
                        }
                    }
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "content": serde_json::to_string(&result_value).unwrap_or_else(|_| "{}".into())
                    }));
                }
                // 所有 tool 响应必须连续；图片 user 消息放在整组响应之后。
                messages.extend(visual_messages);
            } else {
                final_summary = content.to_string();
                if !final_summary.trim().is_empty() {
                    break;
                }
            }
        }
        if final_summary.trim().is_empty() {
            Err(format!("已达到最大步数 {max_steps}，任务未完成；请查看最后截图和操作记录"))
        } else {
            Ok(final_summary)
        }
    }

    async fn chat(&self, messages: &[Value]) -> Result<Value, String> {
        let base = self.settings.base_url.trim_end_matches('/');
        let url = if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        };
        let resp = self
            .client
            .post(url);
        let resp = if self.settings.api_key.trim().is_empty() {
            resp
        } else {
            resp.bearer_auth(self.settings.api_key.trim())
        };
        let resp = resp
            .json(&json!({
                "model": self.settings.model,
                "messages": messages,
                "tools": Tools::schemas(),
                "tool_choice": "auto",
                "temperature": 0.2,
                "stream": false
            }))
            .send()
            .await
            .map_err(|e| format!("模型请求失败: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("模型接口返回 {status}: {}", truncate(&text, 600)));
        }
        serde_json::from_str(&text).map_err(|e| format!("模型响应不是有效 JSON: {e}"))
    }
}

fn compact_result(name: &str, value: &Value) -> Value {
    if name == "rb_screenshot" {
        let mut v = value.clone();
        if let Some(obj) = v.as_object_mut() {
            obj.remove("image_base64");
        }
        return v;
    }
    if name == "rb_exec" {
        let mut v = value.clone();
        if let Some(out) = v.get("output").and_then(|x| x.as_str()) {
            if out.chars().count() > 2000 {
                let shortened = out.chars().take(2000).collect::<String>()
                    + "\n…[界面仅显示前 2000 字]";
                v.as_object_mut().map(|o| o.insert("output".into(), json!(shortened)));
            }
        }
        return v;
    }
    value.clone()
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 只保留最近一张截图，避免多步任务中 base64 图像反复上传。
/// 文本工具结果仍保留；下一步需要新画面时模型会重新截图。
fn prune_old_images(messages: &mut Vec<Value>, keep: usize) {
    let image_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let content = m.get("content")?.as_array()?;
            content.iter().any(|c| c.get("type").and_then(|t| t.as_str()) == Some("image_url")).then_some(i)
        })
        .collect();
    let remove_count = image_indices.len().saturating_sub(keep);
    for i in image_indices.into_iter().take(remove_count).rev() {
        if let Some(content) = messages[i].get_mut("content").and_then(|c| c.as_array_mut()) {
            content.retain(|c| c.get("type").and_then(|t| t.as_str()) != Some("image_url"));
            content.push(json!({
                "type": "text",
                "text": "[较早的截图已移除以节省上下文；当前坐标仅对最近一次截图有效。]"
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::prune_old_images;
    use serde_json::json;

    #[test]
    fn keeps_only_latest_image() {
        let mut messages = vec![
            json!({"role":"user","content":[{"type":"image_url","image_url":{"url":"a"}}]}),
            json!({"role":"tool","tool_call_id":"1","content":"ok"}),
            json!({"role":"user","content":[{"type":"image_url","image_url":{"url":"b"}}]}),
        ];
        prune_old_images(&mut messages, 1);
        let first = &messages[0]["content"];
        assert!(first.as_array().unwrap().iter().all(|c| c["type"] != "image_url"));
        assert_eq!(messages[2]["content"][0]["image_url"]["url"], "b");
    }
}
