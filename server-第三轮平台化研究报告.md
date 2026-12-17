# Rebleach 第三轮研究报告：平台化与"全面覆盖远程连接"能力

- 前两轮边界：第一轮 = `server/` 性能/安全/部署审计；第二轮 = SQLite→PG、多实例、TURN 容量、可观测性、RBAC、管理台运维功能。
- **本轮边界**：平台层能力——浏览器接入与媒体平面、多租户与编队、边缘网关与 SFU、会话编排/录制/中继、MCP 与事件集成、开源选型与许可证。前两轮的结论（WAL、批量落库、租约 presence、PG 迁移路径、角色表、压测场景）不再复述，只在需要衔接处引用。
- 只做调研，未修改仓库代码；除本报告外工作区无新增文件。

---

## 1. 平台能力缺口地图（先给结论）

### 1.1 三条决定架构走向的硬事实（本轮新增的代码级证据）

| 事实 | 证据 | 对平台化的含义 |
|---|---|---|
| **媒体不走 RTP**，视频/音频/输入/终端全部走 **WebRTC DataChannel** | `client/src/session.rs`：`media_dc_init()` = `ordered:false, max_retransmits:0`，H.264 分片帧；`audio` DC 推送 16kHz mono i16 PCM；`input` DC = ordered + 3 次重传；`term` 独立 DC | **SFU/MCU 不能直接接入**（没有可路由的 RTP 流）。浏览器客户端必须自己实现 DC 分帧 + WebCodecs 解码，而不是"订阅一路视频" |
| 视频编码是 **openh264**，拥塞控制是**应用层 AIMD**（`MediaFeedback`: 帧数/丢帧/吞吐/抖动/RTT；`Ping/Pong` 1s） | `Cargo.toml` `openh264 0.8`；`ControlMsg::MediaFeedback/RequestKeyframe/SetQuality` | 浏览器端解码可复用（H.264 广泛支持），但 `SetQuality`/关键帧请求等策略要原样实现，否则 Web 端码率失控 |
| 已存在**终端与隧道链路**（`Term*`/`Tunnel*`），且有一个被控端可被**多个主控端**同时连接 | `client/src/cli.rs` 中 `LinkEvent::Term/Tunnel`；第一轮报告"多路会话"结论 | "录制 bot""Web 控制器""AI 代理"都可以作为**额外一个 peer**接入，不需要改媒体路径——这是本报告最重要的架构杠杆 |

### 1.2 缺口地图

| 能力 | 现状 | 平台级目标 | 差距性质 |
|---|---|---|---|
| 浏览器接入 | ❌ 只有 Tauri 桌面端 | 免安装 Web 控制台（Chrome/Edge 优先，Safari 降级） | 新增客户端（协议兼容可实现） |
| 无 Agent 目标（RDP/VNC/SSH） | 仅有内置 SSH 终端/隧道 | 对无 Agent 机器的统一接入 | 需引入 guacd 类代理或自研 |
| 一对多观看 | agent 每路会话独立上行 | 大屏监控/培训场景 1:N 广播 | 需媒体面改造（成本 XL） |
| 多租户 | 单租户、单管理员 | 租户隔离 + 配额 + 独立审计 | 数据模型 + 鉴权重构 |
| 编队/分组 | 无 | 设备编队 + 策略包 + 批量操作 | 新增模型与 UI |
| 会话编排 | 隐式（Connect 即开会话） | 显式会话对象/状态机/接管/录制策略 | 新增领域模型 |
| 录制 | 无 | 合规录像（可检索、可导出、加密） | 需"旁路 peer"或媒体改造 |
| 文件中继 | 主控↔被控 P2P over DC（base64 JSON 分块） | Web/审计场景需服务端中继 + 配额 + 扫描 | 新增中继服务 |
| 剪贴板 | 双向文本同步 | 策略化（允许/禁止/仅文本/脱敏）+ 审计 | 策略层 |
| MCP/AI 接入 | 仅 `ai_audit` 接收端（第一轮已建） | AI 作为一等控制器（工具面 + 审批 + 审计） | 新增 MCP 服务 |
| 事件/集成 | 无 | webhook + 事件总线 | 新增 |
| 许可证合规 | 未评估 | 组件白名单 + SBOM | 流程 |

---

## 2. 主题一：Web 客户端与浏览器接入

### 2.1 三条路线，先排除两条

| 路线 | 机制 | 与现有协议的关系 | 结论 |
|---|---|---|---|
| **A. 原生 Web 客户端** | 浏览器实现 Rebleach 的 DC 协议：`media` DC 收 H.264 分片 → **WebCodecs `VideoDecoder`** 解码 → canvas；`audio` DC 收 16k PCM → AudioWorklet 重采样播放；`input`/`ctrl` DC 发送既有控制消息 | **完全兼容**当前 agent（agent 不需要任何改动） | ✅ **首选**。工作量集中在浏览器侧，不引入服务器媒体成本 |
| B. 服务端转码（Guacamole/Kasm 形态） | 服务端用 guacd/自研把画面转成 VNC/RDP/自有协议再喂给浏览器 | 需要"DC → 帧 → 服务端编码 → 浏览器画布"的转码网关 | ❌ 不作为主路径：每会话额外占用服务器 GPU/CPU 与带宽，且丢失端到端加密语义 |
| C. noVNC 桥 | 被控端暴露 VNC Server，websockify 转 WS | 与 Rebleach 协议无关，等于换一套采集/输入栈 | ❌ 仅适合实验；VNC 无 H.264、延迟与安全均劣化 |

**关键判据**：路线 A 的唯一硬门槛是浏览器能力——`RTCPeerConnection` 的 `ordered:false`/`maxRetransmits:0` 数据通道、`VideoDecoder`（H.264 avcC）、`AudioWorklet` 在 Chrome/Edge 均已稳定；Safari 的 WebCodecs H.264 解码在较新版本可用但需要能力探测与回退（回退到"仅终端 + 文件"模式）。

### 2.2 原生 Web 客户端实现清单（按风险排序）

| 项 | 要点 | 风险 |
|---|---|---|
| 信令接入 | 浏览器先连 `/ws`，发 `Register{role:controller}`，再走 `Incoming/Connect/Sdp/Ice`；需要 **Web 端身份**（不能共用设备私钥） | 账号体系未就绪前，只能发短期"会话票据"（见 §6.1） |
| 数据通道参数 | 必须按现有 `RTCDataChannelInit` 建 `media/input/ctrl` 三类通道；`media` 必须 `ordered:false` | 参数不一致会退化为可靠有序 → 视频 HOL 阻塞 |
| H.264 解码 | 需处理分片重组、SPS/PPS（avcC 组装）、IDR 请求（`RequestKeyframe`）、丢帧统计回填 `MediaFeedback` | 若 Web 端不回填反馈，AIMD 会误判为"网络好"而持续升码率 |
| 输入 | 键位映射沿用 `KeyDown/KeyUp/mods`；鼠标需 `MouseMoveAbs` 与缩放换算 | 浏览器快捷键冲突（Ctrl+W 等）需"捕获模式" |
| 音频 | PCM 16k → 48k 重采样；浏览器自动播放策略要求用户手势 | 首次无声是常见投诉 |
| 剪贴板 | `navigator.clipboard.readText` 需权限与用户手势；写回同理 | 权限被拒需降级为手动粘贴 |
| 文件 | `FileChunk` 是 base64 JSON 分块，Web 端可直接复用；落盘用 `showSaveFilePicker`（Chromium）或流式下载 | 大文件内存占用；需分块限流 |
| 安全 | 浏览器侧无法做 peer 公钥 TOFU 的同等保证；应由服务端在 `Incoming` 下发已 pin 的公钥 | 需要协议字段（或复用 `peer_pubkey`） |

**建议的实现形态**：`web/` 目录下新增独立静态站点（无构建链也可以，vanilla + 少量 TS 可选），复用现有 `WsMsg`/`ControlMsg` 的 **JSON 定义**；把协议常量抽成一份 `protocol.json` 供 TS/Rust 双端生成（这是第一轮"双副本"问题的自然解决方案，且不需要改 Rust 代码）。

### 2.3 Guacamole / noVNC / Kasm：定位不是"替代"，而是"补 agentless 面"

| 组件 | 许可证 | 用途 | 适配点 | 结论 |
|---|---|---|---|---|
| Apache Guacamole（guacd + guacamole-client） | Apache-2.0 | 无 Agent 目标：RDP/VNC/SSH/Telnet 的统一 HTML5 接入；自带会话录制（guacenc） | 通过 `/tunnel` WebSocket 与 guacd 通信；需把 Guacamole 的用户/设备映射到 Rebleach 的租户与地址簿；录制产物需纳入 Rebleach 的保留策略 | ✅ 推荐为 **agentless 接入面**（独立进程/容器，Apache-2.0 无传染风险） |
| noVNC | MPL-2.0 | 纯前端 VNC 客户端 | 只解决"看 VNC"，无 RDP/SSH、无审计、无录制 | ⚠️ 仅作参考实现（可借鉴其 canvas/键盘映射代码，注意 MPL 文件级 copyleft） |
| websockify | LGPL-3.0（以仓库为准） | TCP↔WS 桥 | 若用需独立进程部署，避免静态链接 | ⚠️ 能不用就不用（Go/Rust 自写桥 200 行） |
| Kasm Workspaces | 商业（Community 免费但闭源） | 容器化桌面 + 浏览器接入 | 无法嵌入、无源码审计、二次开发受限 | ❌ 不选（与自托管/可审计定位冲突） |
| xterm.js | MIT | 浏览器终端（复用现有 `term` DC） | 需实现 `term-dc` 的二进制/文本帧适配 | ✅ 推荐（Web 控制台里的终端页） |

**平台结论**：Web 控制台分两个页签——「Agent 设备」（路线 A，自研 Web 客户端）与「无 Agent 目标」（Guacamole iframe/反代）。两者共用同一套租户、授权、审计，但**媒体路径完全不同**，不要试图统一。

---

## 3. SFU/MCU 评估：为什么现在不该引入

### 3.1 现状不支持 SFU

- SFU 的前提是"服务端能按需转发 RTP 流"。当前媒体是 DC 上的 H.264 分片，SFU 无法解析，也就无法选择性转发。
- 要在 DC 上做"服务端分发"（一台 agent 上行，服务端复制给 N 个观看者），服务端必须**终止 DTLS/SCTP**，即成为一个 WebRTC peer——这其实就是"MCU 网关"，只是转发单位是 DC 消息而不是 RTP 包。
- 直接后果：成本从"带宽 × N"变成"服务端 CPU（每会话解密 + 重组 + 复制）+ 带宽 × N"，并引入单点。

### 3.2 何时才值得引入

| 场景 | 当前方案（agent 多路上行） | 引入 MCU/SFU 后 | 是否值得 |
|---|---|---|---|
| 1 主控 + 1 被控 | 1 路上行 | 无差别 | ❌ |
| 1 被控 + 2–3 观看 | 2–3 路上行（编码一次、分发多次） | 略省带宽 | ❌ 不值得 |
| 1 被控 + 10+ 观看（大屏/培训） | 10+ 路上行，agent 上行打满 | 1 路上行 + 服务端分发 | ✅ 值得 |
| 跨区域观看 | TURN 中继 | 边缘分发 | 视带宽成本 |

**判据**：当"单设备并发观看数中位数 > 3"或"agent 上行成为投诉来源"时才立项；否则应该做的是**限制并发观看数**（产品策略）而不是上媒体服务器。

### 3.3 短名单（若未来引入）

| 组件 | 许可证 | 与 Rebleach 的匹配度 | 说明 |
|---|---|---|---|
| LiveKit（SFU，Go + Rust SDK） | Apache-2.0 | 中 | 只处理 RTP；需先让 agent 产出 RTP（媒体面重写） |
| mediasoup（C++ 库） | ISC | 中 | 作为库嵌入需要 C++ 构建，跨平台运维成本高 |
| Janus（C，插件式） | GPL-3.0 | 低 | GPL 传染，只能独立进程 + 网络协议隔离；插件模型偏重 |
| Jitsi Videobridge | Apache-2.0 | 低-中 | 面向会议，非"单桌面广播" |
| Pion（Go WebRTC 库） | MIT | 高（自研 MCU） | 若要"DC 级 MCU"，用 Pion 或 webrtc-rs 自研比引入 SFU 更现实 |
| MediaMTX | MIT | 低 | 面向 RTSP/WebRTC 直播，非交互 |

**建议**：SFU 短名单里真正可用的只有 LiveKit / Pion 自研两条；但在"DC 媒体"现实下，**自研 MCU（webrtc-rs，与 agent 同栈）** 比引入 SFU 更省心，因为可以复用现有分帧与拥塞控制逻辑。

---

## 4. 主题二：多租户、编队、RBAC/SSO、API token 与审计

> 与第二轮的边界：第二轮给了"角色表 + 认证三级阶梯"；本轮给**租户隔离模型、策略引擎选型、编队（fleet）抽象、令牌与审计的租户化**。

### 4.1 租户隔离模型（三选一，建议 RLS）

| 方案 | 机制 | 优点 | 缺点 | 结论 |
|---|---|---|---|---|
| 独立库/独立实例 | 每租户一套 DB 与服务 | 隔离最强、备份独立 | 运维成本线性增长 | 仅超大型客户 |
| Schema-per-tenant | PG 每租户一个 schema | 隔离较好、迁移可分批 | 连接池与迁移脚本复杂 | 中间态 |
| **共享表 + `tenant_id` + PG RLS** | 所有表加 `tenant_id`，`SET LOCAL app.tenant_id` + RLS 策略 | 运维单一、成本最低 | 依赖 RLS 正确性；跨租户查询要显式绕过 | ✅ **推荐**（配合"所有 SQL 必须带 tenant 上下文"的代码规范 + 测试） |

配套要求：
- `devices/grants/users/audit/ssh_keys/enroll_tokens/ai_audit/releases` 全部加 `tenant_id`；
- `ai_audit` 主键改为 `(tenant_id, stream_id, seq)`，避免跨租户 stream 撞名；
- TURN 每租户独立 `realm` 与 secret（或至少独立 username 前缀），配额按租户计；
- 每租户的 `--max-clients`、注册速率、AI 审计批量上限独立配置；
- 审计导出按租户切分（`GET /api/v1/audit?tenant=` 仅 `owner`/`auditor` 可见）。

### 4.2 编队（fleet / 设备编队）

平台化不同于"设备分组"的地方在于**策略随编队走**：

```
fleets(id, tenant_id, name, parent_id, path)
device_fleets(device_id, fleet_id)
fleet_policies(fleet_id, key, value)   -- 如 allow_clipboard=false, recording=required,
                                       -- max_concurrent_viewers=2, idle_timeout=300,
                                       -- allowed_controller_tags=[...]
```

- 策略**继承**（父编队 → 子编队 → 设备覆盖），解析结果缓存；
- 策略求值点必须在服务端（`Connect`/`Sdp` 时读取），不能只在前端隐藏按钮；
- 编队是批量部署与灰度更新的天然选择器（第二轮的 group 概念在这里升级为 fleet）。

### 4.3 策略引擎：应用内 RBAC vs 外部引擎

| 方案 | 表达力 | 运维成本 | 适用 | 结论 |
|---|---|---|---|---|
| 应用内 RBAC（角色 + 资源范围） | 中 | 0 | 角色 ≤ 8、范围 ≤ 3 层 | ✅ **先做这个**（第二轮已规划） |
| OPA / Cedar（策略即代码） | 高 | 需部署 + 策略发布流程 | 租户自定义策略、合规审计留痕 | ⏳ 有 ≥3 个"策略差异大"的租户时再引入 |
| OpenFGA / SpiceDB（ReBAC，Zanzibar 模型） | 很高（关系图） | 高（新存储 + 一致性模型） | "谁能访问哪台设备"天然是关系图 | ⏳ 暂缓；当出现"共享设备给外包团队"这类需求再评估 |

许可证：OPA（Apache-2.0）、Cedar（Apache-2.0）、OpenFGA（Apache-2.0）、SpiceDB（Apache-2.0）——都不构成许可障碍，真正的成本是**策略版本管理与测试**。

### 4.4 SSO / IdP

| 组件 | 许可证 | 定位 | 备注 |
|---|---|---|---|
| Keycloak | Apache-2.0 | 功能全（OIDC/SAML/LDAP/SCIM 部分） | JVM，内存占用偏高；适合已有 Java 运维能力 |
| Zitadel | Apache-2.0 | 云原生、多租户原生 | 多租户映射与 Rebleach 租户模型契合度高 |
| Casdoor | Apache-2.0 | 轻量、中文文档好 | 生态较小 |
| Authelia | Apache-2.0 | 仅做前向鉴权（无用户目录） | 适合"给管理台加一道 SSO"，不能替代 IdP |
| 纯 OIDC 客户端（不引入 IdP） | — | 只对接企业现有 IdP | ✅ 自托管产品最省事：**我们不提供 IdP，只做 OIDC RP** |

**建议**：Rebleach 只做 **OIDC RP（Authorization Code + PKCE）+ 群组→角色映射 + SCIM（可选，P2）**；把 IdP 交给客户。这避免了"自带 IdP 等于自带一套用户运维"的陷阱，也让 SSO 与多租户解耦（租户 ↔ IdP realm 一对一）。

### 4.5 API Token（租户化设计）

| 设计点 | 建议 |
|---|---|
| 存储 | 只存 `sha256(token)`，前 8 位明文用于展示与检索 |
| 结构 | `rbk_<tenant>_<keyid>_<secret>`，便于定位与轮转 |
| 权限 | `scopes`（`devices:read`、`sessions:start`、`grants:write`、`audit:read`、`ai:audit`）+ `tenant_id` 绑定 + 可选 `fleet_id` 限制 |
| 生命周期 | 过期时间必填（默认 90d）；支持"双 token 并行"轮转（新旧同时有效 ≤24h）；`last_used_at` 与来源 IP 记录 |
| 审计 | 创建/轮转/使用/吊销全部落审计，`actor=token:<keyid>` |
| 风险 | 令牌泄露 → 建议默认最小 scope + 绑定 fleet + 异常使用告警（同一 token 多地 IP） |

### 4.6 审计与合规（本轮增量：租户化 + 外送）

- **租户级保留策略**：租户可配置 90/180/365 天，`owner` 可延长不可缩短（合规下限）；
- **外送 SIEM**：`syslog`（RFC5424，CEF/LEEF 可选）+ webhook 双通道；失败重试与本地缓冲，避免"SIEM 不可用导致审计阻塞"；
- **不可否认**：沿用第二轮的"每小时锚点哈希链"，并把锚点定期写入租户指定的 WORM 存储；
- **导出格式**：CSV（人看）+ JSONL（机器）+ 可选 `OCSF` 映射（对接安全平台）；
- **擦除权**：`DELETE /devices/{id}` 软删 + 审计脱敏（保留事件类型与时间，抹去 hostname/ip 明细）。

---

## 5. 主题三：网关、反向代理、TURN/SFU 的部署与容量

### 5.1 边缘网关选型

| 组件 | 许可证 | WS 能力 | 多租户路由 | 结论 |
|---|---|---|---|---|
| Caddy | Apache-2.0 | 好（自动 TLS/ACME、`reverse_proxy` 原生 WS） | 按 Host/Path | ✅ **默认**（现有部署已在用，延续） |
| Traefik | MIT | 好（动态配置、K8s CRD） | 中间件链 | ✅ 容器化部署首选 |
| Envoy | Apache-2.0 | 很好（最细粒度限流/熔断/mTLS） | `virtual_hosts` + RBAC | ⏳ 规模 > 10 万连接或需要 L7 限流时引入 |
| Nginx | BSD-2-Clause | 好（需显式 `Upgrade` 头） | `server_name` | ⚠️ 能用但配置易错 |

关键参数（无论选哪个）：`proxy_read_timeout` ≥ 心跳间隔 × 3（当前 15s → 建议 60s）、`proxy_buffering off`（WS）、连接数上限与 `worker_connections`、`client_max_body_size`（AI 审计 2 MiB）。

### 5.2 多租户域名与证书

- 形态一：`{tenant}.signal.example.com`（通配证书 `*.signal.example.com`）→ 简单，但通配证书泄露影响全部租户；
- 形态二：每租户独立域名 + 按需 ACME（Let's Encrypt 有速率限制：每域名每周 50 张）→ 更安全，需要证书管理；
- 建议：**默认形态一 + 支持自定义域名（BYO domain）**，自定义域名走 Caddy `on_demand_tls` + `ask` 端点校验归属。

### 5.3 媒体平面三种形态与成本

| 形态 | 延迟 | 服务器成本 | 可控性（录制/审计） | 适用 |
|---|---|---|---|---|
| P2P（现状） | 最低 | 0 | 低（服务端看不到媒体） | 默认 |
| TURN 中继 | +10–40ms | 带宽（coturn 不解密，仍不可录制） | 中（可统计流量） | NAT 失败/合规要求走固定出口 |
| MCU 网关（自研/旁路 peer） | +30–80ms | CPU + 带宽 | 高（可录制/水印/转码） | 合规录像、1:N 观看、AI 视觉分析 |

容量换算（用于容量规划，非精确值）：MCU 的 CPU 成本 ≈ `会话数 × 解码+重组开销`；H.264 1080p 在单核上重组+封装约可支撑数十路（取决于分片大小与是否转码），**转码才是真正的成本分水岭**（一路 1080p 软编约 0.5–1 核）。因此录制应优先"**只重组不转码**"（直接把 Annex-B 写进 MP4/WebM），避免进入转码路径。

### 5.4 TURN 与 SFU 的部署边界

- TURN 离用户越近越好（每区域 1–2 台），SFU/MCU 离被控端越近越好（数据源侧）；
- 二者不要混部：coturn 对 CPU 不敏感但对网络栈敏感（conntrack/端口），MCU 反之；
- 跨区域时优先"**被控端就近 MCU**"，避免把原始码流跨洋传输。

---

## 6. 主题四：会话编排、录制、文件中继、任务队列

### 6.1 会话编排（新增领域模型）

建议引入显式 `session` 对象，而不是"Connect 即会话"：

```
sessions(id, tenant_id, device_id, controller_id, kind, state,
         started_at, ended_at, recording_id, policy_snapshot)
```

状态机：`requested → authorized → signaling → connected → (recording) → closing → closed`，异常出口：`denied`、`timeout`、`evicted`、`failed{reason}`。

必须写死的不变量（每条都要有测试）：
1. 同一 `(device, controller)` 同时最多 1 个会话；
2. 设备维度的并发会话数受 fleet 策略限制（默认 1，培训场景可调）；
3. "接管"必须显式（`takeover=true`）并产生审计，不能静默顶掉；
4. 空闲超时（无输入且无媒体反馈）由服务端判定，不依赖客户端；
5. 租约/presence 变更（设备换实例）时，会话进入 `signaling` 重试而非直接 `failed`。

**会话票据（session ticket）**：Web 客户端与 AI 代理不应持有设备长期身份，而是先用 API token / 用户会话兑换一次性 ticket（`POST /sessions/{id}/ticket` → 30s 有效、绑定 client IP 与 device_id），再用 ticket 走 `Register`。这样既解决 Web 端身份问题，也让会话与审计一一对应。

### 6.2 录制：三种落点，推荐"旁路 peer"

| 落点 | 实现 | 优点 | 缺点 |
|---|---|---|---|
| A. Agent 本地录制 | 被控端直接写文件，事后上传 | 零服务端成本 | 可被被控端删除/篡改，合规性弱；上传前无感知 |
| **B. 旁路录制 peer（推荐）** | 用 `webrtc-rs` 以"第三个控制端"身份加入会话，收 `media` DC 分片 → 重组 H.264（Annex-B）→ 封装 MP4/WebM；同时收 `input` 事件做时间轴 | 不改媒体路径、不转码、可加密、可水印；与被控端解耦 | 每路录制多一份下行带宽（与观看者相同）；需要 agent 允许"只读 peer" |
| C. MCU 网关录制 | 媒体经服务端 MCU，集中录制 | 1:N 场景最优 | 需要 MCU（§3），成本最高 |

**B 方案的前置条件**：协议需要一个"录制角色"（`role=recorder`）或复用 controller 角色 + `caps` 标记；授权上可做成"fleet 策略 `recording=required` 时自动挂载 recorder"。这与第一轮的"Register 签名"改造天然合并——recorder 也应有身份签名。

**存储与合规**：分片写对象存储（S3 兼容）+ 服务端加密（KMS/age），保留策略按租户；元数据（会话、设备、操作者、时长、哈希）写 DB 并纳入审计；**录制文件哈希上链/入锚点**，使"录像被替换"可被发现。

### 6.3 文件与剪贴板中继

现状：文件走 `FileOffer/FileChunk/FileDone`，base64 JSON 分块，P2P。平台化后的变化：

| 场景 | 是否需要服务端中继 | 原因 |
|---|---|---|
| 桌面客户端 ↔ 被控端 | 否（现状） | P2P 已可 |
| **Web 客户端 ↔ 被控端** | **是** | 浏览器要与 agent 建 DC 也能 P2P，但企业网络常禁 UDP/直连，需 TURN；且文件审计要求服务端可见 |
| AI 代理 ↔ 被控端 | 视部署 | 若 AI 侧无法建 DC，则走中继 |
| 跨租户/跨区域传输 | 是 | 企业策略通常要求"落地扫描" |

中继服务要点：流式（不要 base64 膨胀 33%）、分块校验（每块 sha256）、配额（每租户/每会话）、病毒扫描（ClamAV，独立进程，GPL-2.0 需注意"独立进程调用"边界）、DLP 规则（按扩展名/大小/关键字）、审计（文件名、大小、哈希、方向、结果）。

剪贴板：策略三态（`off/text-only/allow`）+ 大小上限 + 敏感模式（正则命中即阻断并审计）+ 禁止文件列表；Web 端需处理浏览器剪贴板权限的异步性。

### 6.4 任务队列

| 阶段 | 方案 | 覆盖场景 | 结论 |
|---|---|---|---|
| Q1 | **DB outbox 表 + 轮询 worker** | 审计外送、webhook 投递、录制后处理、批量部署 | ✅ 先做（零新依赖，事务内写 outbox 保证一致性） |
| Q2 | NATS JetStream | 事件总线、多实例消费、重放 | ⏳ 多实例化后引入（Apache-2.0） |
| Q3 | Temporal | 长流程编排（灰度发布、批量迁移、录像合规流水线） | ⏳ 流程 ≥ 5 步且有补偿逻辑时引入（MIT） |

反模式：不要用 Redis List 当任务队列（无确认/无重放/丢任务），也不要把长任务放在 HTTP 请求里同步执行（批量部署尤其）。

---

## 7. 主题五：MCP / Agent 平台集成

### 7.1 三种拓扑

| 拓扑 | 描述 | 优点 | 缺点 | 适用 |
|---|---|---|---|---|
| M1 每会话 sidecar MCP | 每个远控会话起一个本地 MCP server，工具面 = 该会话 | 权限天然收敛 | 进程多、发现难 | 单机实验 |
| **M2 中央 MCP gateway（推荐）** | 一个 MCP server 暴露"平台工具"，内部路由到设备/会话；鉴权用 API token + 租户 | 统一鉴权/审计/限流；可复用现有 grants | 需要工具→授权的映射设计 | 平台化 |
| M3 平台托管 Agent | Rebleach 内跑 LLM agent，直接调用内部工具 | 体验最好 | 模型成本、供应商锁定、合规 | 后续 |

### 7.2 工具面设计（M2）

| 工具 | 语义 | 授权映射 | 审计 |
|---|---|---|---|
| `devices.list` / `devices.get` | 编队内设备发现 | token scope + fleet | 读审计 |
| `sessions.open{device_id, mode}` | 开会话 | **必须**有有效 grant（或 AI 专用 grant 类型） | `session_open` + ticket |
| `screen.screenshot` | 抓帧（来自录制 peer 或 agent 单帧） | 会话内 | 每 N 次聚合审计 |
| `input.click/type/key` | 输入注入 | 会话内 + 策略（是否允许输入） | 采样 + 全量 AI 审计链 |
| `clipboard.get/set` | 剪贴板 | 策略 | 敏感内容脱敏后记录 |
| `files.put/get` | 文件中继 | 配额 + 扫描 | 全量 |
| `exec.terminal` | 终端（复用 `term` DC） | 高权限，需显式开关 | 全量命令记录 |

**关键设计**：AI 的"授权"应独立于人类 grant（`grant.kind = human|ai`），并强制 `max_duration` 与"随时可撤销"；撤销后 MCP 工具调用立即失败（复用第一轮的 `Evict` + 会话状态机）。

### 7.3 MCP gateway 选型

| 组件 | 许可证 | 定位 | 结论 |
|---|---|---|---|
| 自研最小网关（Rust，复用现有 auth/audit） | 自有 | 只实现 MCP 的 `tools/list`、`tools/call`、streaming | ✅ **首选**（工具面小，自研最可控） |
| IBM ContextForge（MCP Gateway） | Apache-2.0 | 多 MCP server 聚合、策略、可观测 | ⏳ 需要聚合第三方 MCP 时评估（以仓库 LICENSE 为准） |
| Docker MCP Gateway | 需复核（以仓库为准） | 容器化 MCP server 管理 | ⏳ 适合容器化 AI 工具链 |
| Envoy AI Gateway | Apache-2.0 | LLM 流量治理（非 MCP 语义） | ❌ 不匹配 |

### 7.4 Webhook 与事件总线

事件目录（最小集）：`device.registered`、`device.online/offline`、`session.opened/closed`、`grant.created/revoked/expiring`、`recording.ready`、`audit.anchor.created`、`ai_audit.batch_received`。

投递语义：at-least-once + 幂等键（`event_id`）+ 指数退避 + 死信队列；签名 `X-Rebleach-Signature: t=<ts>,v1=HMAC-SHA256(body)`；接收方需校验时间窗（±300s）防重放。

与 `ai_audit` 的衔接：MCP 工具调用产生的结构化事件直接进 `ai_audit` 链（第一轮已实现的端点），平台侧只做"转发 + 锚点"，不重复造审计。

---

## 8. 组件短名单总表

| 层 | 组件 | 许可证 | 角色 | 结论 |
|---|---|---|---|---|
| Web 客户端 | 自研（TS + WebCodecs + xterm.js） | 自有 / xterm.js MIT | Agent 设备接入 | ✅ 首选 |
| Agentless | Apache Guacamole（guacd + client） | Apache-2.0 | RDP/VNC/SSH 接入 + 录制 | ✅ 接入面二 |
| 终端 | xterm.js | MIT | Web 终端 | ✅ |
| 网关 | Caddy / Traefik | Apache-2.0 / MIT | TLS、WS 反代、限流 | ✅ 默认 Caddy |
| 边缘 | Envoy | Apache-2.0 | 大规模 L7 治理 | ⏳ 规模触发 |
| TURN | coturn | BSD-3-Clause | 中继 | ✅ 多实例轮转 |
| MCU（未来） | 自研 webrtc-rs / Pion | 自有 / MIT | 1:N、录制集中化 | ⏳ 观看数触发 |
| SFU（备选） | LiveKit | Apache-2.0 | RTP 媒体路由 | ⏳ 仅在媒体面改 RTP 后 |
| IdP | 客户自有（OIDC RP） | — | SSO | ✅ 不自带 IdP |
| 策略 | OPA / Cedar | Apache-2.0 | 策略即代码 | ⏳ 多租户策略差异大时 |
| 事件 | NATS JetStream | Apache-2.0 | 事件总线 | ⏳ 多实例后 |
| 队列 | DB outbox → NATS → Temporal | — / Apache-2.0 / MIT | 异步任务 | ✅ 渐进 |
| 对象存储 | S3 兼容（MinIO AGPL / 云 S3） | AGPL-3.0 / 商业 | 录制与包 | ⚠️ MinIO 仅作独立服务 |
| 录像封装 | FFmpeg（LGPL 构建）/ 自研 MP4 muxer | LGPL-2.1+ / 自有 | 封装与转码 | ✅ 仅封装，避免 x264（GPL） |
| 病毒扫描 | ClamAV | GPL-2.0 | 文件中继扫描 | ⚠️ 独立进程调用 |
| MCP | 自研网关 | 自有 | 工具面 | ✅ |
| 可观测 | Prometheus/Grafana/Loki/Tempo | AGPL-3.0 / Apache-2.0 | 指标日志追踪 | ✅ 独立服务 |

**许可证红线**：GPL/AGPL 组件一律以**独立进程 + 网络协议**方式集成（不链接、不静态库、不修改后内嵌）；FFmpeg 使用 LGPL 构建（禁用 `--enable-gpl` 与 x264）；MPL（noVNC）只借鉴思路不复制文件；Kasm 类闭源不选。

---

## 9. 平台架构（目标形态）

```
                         ┌──────────────── 边缘层 ────────────────┐
  浏览器 / Tauri / AI ───▶ Caddy(或 Traefik/Envoy)  TLS·WS·限流·租户路由
                         └───────┬───────────────────┬────────────┘
                                 │                   │
                     ┌───────────▼─────────┐  ┌──────▼─────────────┐
                     │ 信令/控制面 (axum)   │  │ Guacamole 接入面    │
                     │ - 认证/会话/策略求值 │  │ (RDP/VNC/SSH)      │
                     │ - presence 租约      │  └──────┬─────────────┘
                     │ - grants/审计/AI审计 │         │
                     └───┬───────┬──────────┘         │
        ┌────────────────┘       └──────────┐         │
        │                                   │         │
 ┌──────▼──────┐   ┌──────────────┐  ┌──────▼──────┐  │
 │ Postgres    │   │ NATS/队列     │  │ 录制 bot 池  │◀─┘(仅 agent 面)
 │ (RLS 多租户) │   │ (事件/任务)   │  │ (webrtc-rs) │
 └─────────────┘   └──────┬───────┘  └──────┬──────┘
                          │                 │
                   ┌──────▼──────┐   ┌──────▼──────┐
                   │ Webhook/    │   │ 对象存储 +   │
                   │ SIEM 外送   │   │ KMS(录像)   │
                   └─────────────┘   └─────────────┘

  媒体平面：  主控 ◀── P2P / TURN ──▶ 被控端（现状不变）
              录制 bot / Web 端 作为额外 peer 加入（无需改媒体路径）
```

三个关键设计选择：
1. **控制面与媒体面解耦**：控制面可水平扩展（第二轮租约方案），媒体面保持 P2P（零服务器成本）；
2. **能力叠加而非重写**：Web 客户端、录制 bot、AI 代理都是"再一个 peer"，避免媒体路径二次改造；
3. **多租户在数据层兜底**（RLS），在策略层表达（fleet policy），在审计层留痕。

---

## 10. 分阶段路线

| 阶段 | 内容 | 进入判据 | 完成判据 |
|---|---|---|---|
| **P0 平台骨架** | 多租户数据模型（`tenant_id` + RLS）+ fleet 表 + 会话对象与状态机 + 会话票据 + API token | 已有第二个真实使用方（团队/客户） | 跨租户越权测试全绿；会话状态机不变量测试覆盖 |
| **P1 Web 控制台（Agent 面）** | 自研 Web 客户端（DC 协议 + WebCodecs + xterm.js）+ 浏览器能力探测与降级 | P0 的票据与鉴权就绪 | Chrome/Edge 上"看+控+终端+文件"可用；Safari 降级不崩 |
| **P2 合规与录像** | 旁路录制 peer + 对象存储 + 锚点 + 保留策略 + SIEM 外送 | 有首个合规客户要求录像 | 录制可检索/可导出/哈希可校验；删除单条录像可被审计发现 |
| **P3 Agentless 面** | Guacamole 集成（设备类型 `rdp/vnc/ssh`）+ 地址簿 + 统一审计 | 出现"无法装 Agent"的目标 | 同一控制台可开 agent 与 agentless 会话，审计格式统一 |
| **P4 编排与集成** | MCP gateway（M2）+ webhook + 事件总线（NATS）+ 批量部署/灰度 | P0–P3 稳定运行 | AI 可通过 MCP 开会话并被授权/审计；事件可被外部消费 |
| **P5 媒体增强（按需）** | MCU 1:N / 录制集中化 / SFU（如需） | 单设备并发观看中位数 > 3 | 上行带宽下降 ≥ 60%；延迟增量 < 50ms |

依赖关系：P1 依赖 P0 的票据；P2 依赖 P1 的 peer 接入抽象（recorder 与 web 共用）；P3 独立但共用审计；P4 依赖 P0 的 token 与 P2 的审计；P5 依赖 P2 的录制 peer。

---

## 11. 风险登记

| 类别 | 风险 | 影响 | 缓解 |
|---|---|---|---|
| 技术 | 浏览器 WebCodecs 兼容性碎片（Safari/iOS 限制多） | Web 端体验不一致 | 能力探测 + 降级模式（终端/文件优先）+ 明确支持矩阵 |
| 技术 | Web 端不回填 `MediaFeedback` 导致码率失控 | 带宽暴涨/卡顿 | 协议要求 + 服务端兜底降档（`SetQuality` 由服务端下发） |
| 技术 | 录制 bot 增加下行带宽，被误认为"平台很贵" | 成本投诉 | 录制按需（策略/手动）+ 只录关键会话 + 只重组不转码 |
| 技术 | 多租户 RLS 配置错误 → 跨租户泄露 | 严重安全事故 | RLS 强制 + 集成测试（每租户一个测试用户）+ 代码规范（禁止裸 SQL） |
| 技术 | 会话票据被窃取（30s 窗口内） | 越权接入 | 绑定 IP + 一次性 + 与设备/控制端双绑 |
| 许可 | GPL/AGPL 组件被链接进闭源产品 | 法律风险 | 独立进程边界 + SBOM + 发布前扫描（`cargo-deny`/`syft`） |
| 许可 | FFmpeg 误用 GPL 构建（x264） | 分发受限 | 固定 LGPL 构建参数 + CI 校验 `ffmpeg -L` |
| 合规 | 录像含敏感信息，保留期过长 | 合规/隐私 | 租户级保留 + 加密 + 按需擦除 + 访问审计 |
| 合规 | 审计外送 SIEM 中断导致证据缺失 | 审计不可用 | 本地缓冲 + outbox + 失败告警（第二轮已有失败计数） |
| 运维 | 组件数量膨胀（Caddy+PG+NATS+guacd+录制池+对象存储） | 自托管门槛升高 | 提供 docker-compose profile（minimal/standard/full）与单机一键部署 |
| 产品 | 一次做太多（Web+录制+MCP+多租户）并行 | 全部半成品 | 严格按阶段判据推进，每阶段可独立交付 |

---

## 12. 验证方法（POC 清单与通过标准）

| POC | 实验 | 通过标准 |
|---|---|---|
| Web 客户端 | Chrome 打开一个真实 Windows 被控端，1080p 观看 10min + 输入 | 端到端延迟 ≤ 桌面端 +30ms；无累积卡顿；CPU 单核 < 60% |
| Safari 降级 | 同上，Safari 最新版 | 视频可用或明确提示降级；终端/文件功能正常 |
| 录制 peer | 同一会话挂接 recorder，录制 5min | 录像可播放、音画同步、`ffprobe` 无误；服务端 CPU 增量可测 |
| 录像完整性 | 替换录像文件后跑校验 | 校验失败并定位会话 ID |
| 多租户隔离 | 租户 A 的 token 访问租户 B 的 device/session/audit | 全部 403/404；无任何数据泄漏（含错误信息） |
| 会话不变量 | 并发 Connect 同一设备 5 次、takeover、超时 | 状态机最终一致；审计完整；无幽灵会话 |
| 文件/剪贴板 | Web 端上传 200MB + 剪贴板命中敏感正则 | 上传限速/配额生效；敏感剪贴板被阻断并审计 |
| MCP | AI 通过 MCP 开会话 → 截图 → 点击 → 关闭 | 全链路有授权校验与 `ai_audit` 记录；撤销 grant 后工具调用立即失败 |
| 事件外送 | webhook 端点抖动 30s | 重试成功、无重复副作用（幂等键生效）、死信可见 |
| 许可证扫描 | CI 跑 `cargo-deny` + 容器镜像 SBOM | 无 GPL/AGPL 链接风险；清单归档 |

---

## 13. 决策建议

**现在做**：多租户数据模型 + fleet + 会话对象/票据（P0）；Web 客户端 POC（P1 的前半），因为它验证了"DC 协议能否被浏览器实现"这个唯一的高风险假设。

**紧接着做**：API token 与审计租户化——它们是 P2/P4 的前置，且改动随端点增多而变贵。

**按需做**：Guacamole（P3，出现 agentless 需求时）、录制 peer（P2，出现合规需求时）、MCP gateway（P4，有 AI 集成客户时）。

**暂缓**：SFU/MCU（除非并发观看数触发）、OPA/OpenFGA（角色与范围够用前）、自带 IdP（只做 OIDC RP）、Kasm（闭源）。

**不要做**：把媒体面改成 RTP 只为"能接 SFU"（成本 XL、收益不确定）；用 Redis List 当任务队列；把长期令牌写进安装脚本；在 P2P 架构上承诺"服务端无感录制"（必须引入录制 peer）。
