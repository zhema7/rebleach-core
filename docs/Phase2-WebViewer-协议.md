# Phase 2 · Web 只读查看端协议（server ↔ agent ↔ 浏览器）

本文是 `feat/web-viewer` 分支的服务端/浏览器侧实现契约，供核心侧在 `client/` 与 `app/` 中并行实现被控端时对齐。
**现有信令与 WebRTC 链路零改动**：所有新增均为加法（新字段带 `#[serde(default)]`、新端点、新消息类型）。

实现位置：
- 服务端：`server/src/main.rs`（票据、`/ws` 票据升级、viewer 注册表、媒体扇出、转发层白名单）
- 页面：`server/web/viewer.html`（`GET /viewer`，公开访问，凭据是票据本身）
- 本地 mock：`server/web/mock-ws.mjs`（零依赖，仅联调用）

---

## 1. 票据签发

```
POST /api/v1/sessions/{id}/ticket
Authorization: Basic … | Bearer rbt_…（scope: sessions:control）
Content-Type: application/json

{ "mode": "view" }        # 可省略 / 空体 → view
```

响应（在 Phase 1 字段基础上新增 `mode`、`ws_url`）：

```json
{
  "ok": true,
  "ticket": "<64 hex>",
  "session_id": "s…",
  "device_id": "200000001",
  "tenant_id": "default",
  "subject": "admin",
  "mode": "view",
  "ttl_secs": 30,
  "expires_at": 1766000000,
  "ws_url": "wss://signal.example.com/ws"
}
```

约束：
- **一次性、TTL 30 秒**，库内只存 `sha256(ticket)`（表 `session_tickets`，新增列 `mode TEXT NOT NULL DEFAULT 'view'`）。
- 绑定 `tenant_id / session_id / device_id / subject`；消费时再与会话行交叉校验，租户或设备被改绑即 `mismatched`。
- `mode` 只接受 `view` / `record`，其它值 `400`；会话不存在 `404`，会话已结束 `409`。
- `ws_url` 优先取 `--public-url`，否则按 `Host` + `X-Forwarded-Proto` 推导（https → wss）。

## 2. `/ws` 票据升级

```
GET /ws HTTP/1.1
Upgrade: websocket
Authorization: Bearer <ticket>
```
浏览器 `WebSocket` 无法设置自定义头，因此**同等支持**：

```
wss://host/ws?ticket=<ticket>
```

服务端顺序（`prepare_viewer`）：校验票据 → 判断被控端是否在线 → **原子消费**票据 → 注册 viewer。
- 票据无效 / 已用 / 过期 / 会话已结束 / 租户或设备不匹配 → `401`，`viewer_ticket_rejected++`。
- 被控端离线 → `409 agent offline`，**票据不消费**，30 秒内设备上线后仍可用。
- 不带票据的连接完全走旧路径（Agent / 主控端行为不变）；带 `Authorization` 但非票据的请求按票据处理并拒绝。

成功后该连接被登记为该 session 的 **viewer / recorder**（注册表按 `device_id` 扇出，`viewer_id = "v" + 12 hex`），并审计 `viewer_join`（含 session、mode、viewer、ip）。

## 3. 通知被控端

```json
{ "type": "incoming", "from": "v1a2b3c4d5e6f", "peer_pubkey": "", "viewer": true }
```

- `viewer: true` 是新增可选字段（`#[serde(default)]`）；旧 Agent 忽略它，不会误判。
- Agent 收到后应把该连接当作**只读查看端**：开始推媒体帧与必要的 ctrl 消息，不等待 SDP/ICE。
- viewer 断开时服务端下发 `{"type":"viewer_left","viewer":"v…","reason":"closed"}`（`WsMsg::ViewerLeft`），Agent 可据此停编码；旧 Agent 忽略未知 `type`。

## 4. 上行：浏览器 → 服务端 → Agent

浏览器只允许发 ControlMsg 形状的 JSON（`t` 字段），服务端在**转发层**白名单校验，其余一律丢弃并 `viewer_messages_blocked++`、写 `warn!` 日志（不写审计，避免刷库）：

| `t` | view | record | 说明 |
|---|---|---|---|
| `hello` | ✅ | ✅ | 协议/能力协商，`caps: ["webcodecs","audio-worklet","feedback"]` |
| `ping` | ✅ | ✅ | 1s 一次，Agent 回 `pong` |
| `request_keyframe` | ✅ | ✅ | 解码失败/2s 无帧时触发 |
| `media_feedback` | ✅ | ❌ | 200ms 一次；record 端不解码，回填会让 AIMD 失真 |
| 其它（`mouse_move`/`key_down`/`clipboard`/`wheel`/`set_quality` …） | ❌ | ❌ | 拒绝 |

白名单内消息包装后转发给 Agent：

```json
{ "type": "viewer_control", "viewer": "v1a2b3c4d5e6f", "session_id": "s…", "payload": "{\"t\":\"media_feedback\",…}" }
```

上行**二进制帧**（浏览器尝试推流）直接拒绝并计数。

## 5. 下行文本：Agent → 服务端 → viewer

Agent 在自己的 WS 连接上发：

```json
{ "type": "viewer_payload", "viewer": "", "payload": "{\"t\":\"stats\",\"fps\":30,\"kbps\":1500,\"buffered\":0}" }
```

- `viewer` 为空 = 推给该设备所有 viewer，否则只推给指定 viewer。
- 服务端解析 `payload` 的 `t` 并做白名单过滤（`payload` 超过 64 KiB 丢弃）：
  允许 `stats` / `pong` / `hello` / `monitors` / `log` / `driver_status`，以及页面专用的
  `{"type":"media_config","audio":{"sample_rate":48000,"channels":2}}`。其它（`clipboard`、`file_*`、`set_*`）不下行。
- 服务端**原样透传** `payload` 文本帧，浏览器按 `t` 解析（与 DataChannel 的 ControlMsg 完全同构）。

连接建立后服务端先给浏览器一帧回执（非 ControlMsg，带 `type`）：

```json
{ "type": "viewer_joined", "viewer": "v…", "session_id": "s…", "device_id": "200000001", "mode": "view", "agent_online": true }
```

## 6. 下行二进制：RBF1 媒体帧

Agent 在 WS 上发**二进制帧**（`magic = "RBF1"`），服务端只校验长度与 `kind`，按 `device_id` 扇出给所有 viewer，不解析 H.264：

| 偏移 | 长度 | 字段 | 说明 |
|---|---|---|---|
| 0 | 4 | `magic` | ASCII `RBF1` |
| 4 | 1 | `kind` | 0 = 视频，1 = 音频 |
| 5 | 1 | `flags` | bit0 = 关键帧；bit1 = 后面还有同 `seq` 分片 |
| 6 | 4 | `seq` | u32 BE，单调递增，用于丢帧统计与分片重组 |
| 10 | 8 | `ts_ms` | u64 BE，采集时刻（毫秒） |
| 18 | 2 | `w_or_rate` | 视频=编码宽；音频=采样率（如 48000） |
| 20 | 2 | `h_or_ch` | 视频=编码高；音频=声道数 |
| 22 | n | `payload` | 视频：Annex-B H.264 访问单元；音频：s16le 交织 PCM |

- 头长固定 22 字节。单帧超过 `--ws-max-frame`（默认 256 KiB）时必须分片：同 `seq`、前序帧 `flags.bit1=1`，最后一帧 `flags.bit1=0`。
- 视频建议 `avc: {format:"annexb"}` 可用，**关键帧内联 SPS/PPS**（页面从 SPS 推导 `avc1.PPCCLL`）。
- 音频固定 s16le 交织，采样率/声道由帧头携带（`media_config` 可选）。
- 未注册连接发的 RBF1 直接丢弃；帧数计入 `media_frames_forwarded` / `media_frames_dropped`。

## 7. 浏览器侧（`/viewer`）

- 票据来源：`?ticket=…` 或页面输入框；连接后显示 canvas、状态栏与日志。
- 解码：`VideoDecoder`（Annex-B、`optimizeForLatency`），`VideoFrame` 直接 `drawImage` 到 canvas（只读，`pointer-events:none`）。
- 音频：`AudioWorklet` + 内联 Blob 模块（PCM 环形缓冲、最多缓存 1 秒）。浏览器自动播放策略会挂起 `AudioContext`，页面显示「开启声音」按钮，点击后 `resume()`。
- 反馈：`hello`（连接时）、`ping`（1s）、`media_feedback`（200ms，含 `recv_fps / lost_frames / goodput_kbps / jitter_ms / rtt_ms`）；`record` 模式不发 feedback。
- 展示：连接状态、会话、分辨率、FPS、码率（kbps）、丢帧、RTT、音频采样率、已解码帧数。
- 降级：非安全上下文、无 `VideoDecoder`、无 `AudioWorklet` 时显示中文提示，**不建立连接**（票据一次性，不能先试后用）。Safari 16.4 以下 / 旧 Firefox 会命中该分支。

## 8. Agent 侧待实现（核心侧并行）

1. `Incoming.viewer == true` 时进入只读推流模式（不建 WebRTC、不处理 SDP/ICE）。
2. 按 §6 发送媒体帧；关键帧内联 SPS/PPS，超限按 `seq` 分片。
3. 处理 `viewer_control.payload`：`ping`→回 `pong`，`media_feedback`→AIMD 输入，`request_keyframe`→立即出 IDR。
4. 用 `viewer_payload` 下发 `stats`/`log`/`monitors`（可选）。
5. `viewer_left` 后停止编码（多 viewer 时按剩余人数决定）。

## 9. 部署与反代

- Caddy/nginx 必须透传 `Upgrade`/`Connection`，并关闭响应缓冲（媒体帧密集），示例与现有 `/ws` 相同。
- 浏览器走 `?ticket=` 时票据会进 access log：票据 30 秒一次性、绑定单会话，风险有界；高安全场景建议反向代理关闭 query 日志，或改为短期会话 Cookie（后续迭代）。
- 无需新增端口或服务；媒体经现有 `/ws` 单跳扇出。

## 10. 限制与风险

- **无端到端加密**：Web viewer 由服务端解密后转发（浏览器不持设备密钥），与 WebRTC 主控端的 TOFU/签名模型不同。
- 录制模式当前只做「只读 + 禁止 feedback」，**不落盘**；服务端录制（写 MP4/对象存储）未实现。
- 媒体扇出为进程内单实例：多实例部署时 viewer 与 agent 必须落在同一实例（后续需 Redis/NATS 总线）。
- 单设备多 viewer 共享同一编码流；无法按 viewer 单独切分辨率/码率。
- `record` 模式同样接收媒体，页面仍会解码显示；仅上行白名单更严格。
- 依赖浏览器 WebCodecs H.264 解码（Chrome/Edge 桌面可靠，Safari/Firefox 视版本）。

## 11. 验证

服务端：

```bash
cargo test -p rebleach-server          # 54 passed
cargo clippy -p rebleach-server --all-targets
```

覆盖：票据 mode/`ws_url`/空体默认 view/非法 mode、票据一次性、会话结束后拒绝、租户改绑拒绝、设备离线 409 且不消费票据、viewer 注册与 `Incoming.viewer=true`、越权 input 拒绝计数、白名单 ctrl 转发、媒体帧二进制透传、断开清理、旧 Basic 兼容。

页面 / mock：

```bash
node server/web/check-viewer.mjs server/web/viewer.html   # 内联脚本 + worklet 语法 + 14 项契约断言
node server/web/mock-ws.mjs --port 8099 --h264 /tmp/mock.h264
# 浏览器打开 http://127.0.0.1:8099/viewer?ticket=mock
```

实测（Chrome 157，mock 提供 640×360@15fps Annex-B 与 48kHz PCM）：`已连接`、分辨率 `640×360`、`15.0 fps`、`~1.6 Mbps`、canvas 像素非黑、feedback 约 5 次/秒、禁用 WebCodecs 后显示降级提示且不建立连接。
