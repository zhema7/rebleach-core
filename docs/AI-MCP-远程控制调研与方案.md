# AI MCP / 智能体远程控制方案调研报告

> 版本：v1.0（调研稿）  
> 日期：2026-12-16  
> 范围：只做调研、选型与方案设计，不修改代码  
> 对象：Rebleach（Windows-only 自托管远程工作站，Tauri 2 主控端/被控端 + axum 服务端 + WebRTC）
>
> 证据等级：**A** = 官方规范/官方文档/可核验源码；**B** = 主流媒体或项目官方 README；**C** = 第三方评测/社区文章，需实测复核。

---

## 0. 结论先行

1. **OpenAI “Skydive” 名称已核实存在，但不能直接套用。** 它是 2026-12-14 发布的 **macOS ChatGPT 桌面端功能**，由语音/文字实时驱动电脑操作，强调低延迟与安全系统；媒体报道其最快模式约 300 次点击/分钟、比既有计算机使用快 10–26 倍，Pro 套餐约 5 小时/周、更高档约 25 小时/周。它**不是开源组件，也不是公开的独立 API**；截至调研日未检索到 OpenAI 官网一手技术页。另有同名商业产品 `skydive.com`，与 OpenAI 无关。[S1][S2][S3]
2. **“不占用被控端前台”在 Windows 上不是单点功能，而是三档能力：**  
   - **L1 窗口级后台**：不抬窗、不移动真实指针、不抢焦点，按窗口/UIA 元素操作；兼容性最好，适合浏览器、Office、常规 Win32。  
   - **L2 独立桌面/子会话**：给智能体一个自己的桌面或 Windows 子会话，完整桌面级 computer use，用户在父会话继续工作。  
   - **L3 独立账户/VM**：真正的安全隔离，适合高风险/不可信任务。  
   推荐 **L1 + L2 组合**，L3 作为高风险任务的升级路径。
3. **Windows 有官方“子会话（Child Session）”机制**：`WTSEnableChildSessions` + 远程桌面 ActiveX `ConnectToChildSession` + `WTSGetChildSessionId`，是绑定到现有用户会话的环回远程桌面会话；同一时刻只允许一个活动子会话，子会话不能锁屏、无屏保/登录页。它比“隐藏桌面”更接近“完整桌面但不占前台”，但依赖 RDP 主机能力，客户端版通常需要 Pro/Enterprise/Education；Anode 明确不支持 Home，该结论仍待官方说明/实测复核。[S14][S15][S16][S17][S21]
4. **MCP 已进入 2026-07-28 版本**：无 `initialize`/会话、请求自描述、多轮请求（MRTR）用于审批/补充参数、Tasks 扩展承载长任务、列表可缓存、认证加固。Rebleach 现有本地 MCP 桥仍是 `2025-03-26` 的最小实现，建议迁移到官方 Rust SDK `rmcp`（Apache-2.0，Rust SDK 对新规范仍是 beta），并注意 `rmcp < 1.4.0` 的 Host 头校验 CVE。[S6][S10][S11]
5. **可复用组件里最值得关注的是 Cua Driver（MIT、Rust、Windows 后台优先）与 Anode（MIT、Windows 子会话方案）**；Windows-MCP、UI-TARS、Agent-S、OmniParser 适合作为参考/可选感知增强；Skyvern（AGPL、浏览器限定）与 Bytebot（Linux 容器桌面）不建议直接用于本项目。[S21][S22][S23][S24][S25][S26][S27][S28]
6. **推荐路线：** 保留现有前台接管作为兼容/人工兜底；先在隔离 VM 做 **窗口级后台（L1）** 与 **Windows 子会话（L2）** 双 PoC；再把 MCP 桥升级为 `rmcp` + 2026-07-28，补任务级授权、审批、集中审计；最后评估 Home 的隐藏桌面兜底、Agent Workspace/Headless Session 与可选视觉 grounding。**不要**把 Skydive、UI-TARS Desktop、Agent-S、Skyvern 直接嵌入主仓库。
7. **最大风险不是“能不能点”，而是“被屏幕内容诱导后能不能不越权”。** 必须把模型输出视为不可信、把屏幕内容视为不可信输入，审批与策略放在模型之外，并默认拒绝 UAC、凭据、支付、安装/删除、安全设置等高风险动作。

---

## 1. 需求与边界

### 1.1 目标

一台主机（主控端）上的智能体，远程操控另一台 Windows 被控端，完成 computer use 类任务：

- 看见屏幕/窗口/控件；
- 决策下一步；
- 执行鼠标、键盘、剪贴板、启动程序等动作；
- 有审批、审计、可中断、可回滚；
- **不占用被控端前台**：不抢用户的鼠标、键盘、焦点，不切换用户正在看的桌面。

### 1.2 “不占用前台”的三层含义

| 层级 | 含义 | 用户感受 | 技术路径 |
|---|---|---|---|
| 不抢输入 | 不移动真实指针、不抢键盘焦点 | 鼠标键盘仍归用户 | 窗口消息/UIA/合成光标 |
| 不切桌面 | 不把用户可见桌面切走 | 屏幕内容不变 | 独立桌面/子会话/隐藏桌面 |
| 不要求解锁 | 锁屏/未登录也能上线 | 无需用户先解锁 | SYSTEM 服务 + 安全桌面注入（现有能力） |

这三层要分开验收。很多方案只能做到第一层，不能做到第二层；反过来，子会话方案能做到第二层，但对 Home 版和部分应用不成立。

### 1.3 不在本期范围

- 不实现具体代码、不改协议、不改数据库；
- 不评估 macOS/Linux 被控端；
- 不承诺游戏、反作弊、DRM 受保护视频等极端场景；
- 不提供法律意见；专利/许可结论需法务复核。

---

## 2. 现有系统盘点

### 2.1 现有 AI 模块

| 组件 | 现状 | 局限 |
|---|---|---|
| [ai/mod.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/mod.rs) | 任务生命周期、三种权限模式、审批请求/决策、事件流、JSONL 审计 | 审批与审计都在主控端本地；无任务级授权范围/时限；审计未上送服务端 |
| [ai/model.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/model.rs) | OpenAI 兼容 Chat Completions 工具循环；截图以 `image_url` data URI 发送；最多 40 步/15 分钟 | 单一模型循环；无计划审批；无 token/成本预算；无多模型路由 |
| [ai/tools.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/tools.rs) | 14 个 `rb_*` 工具：状态、显示器、截图、点击、移动、滚轮、输入、按键、剪贴板、`rb_exec`、等待、完成 | 全部作用于被控端当前前台桌面；无窗口/UIA 语义；无“目标会话”概念 |
| [ai/vision.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/vision.rs) | H.264 旁路解码、最新帧缓存、截图缩放/坐标映射 | 依赖 WebRTC 视频轨；独立会话/后台桌面需要新的取帧路径 |
| [ai/policy.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/policy.rs) | `full_auto` / `high_risk_confirm` / `every_step_confirm` | 只有“读/普通/高”三档；缺少按目标、按应用、按域名的细粒度策略 |
| [ai/bridge.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/bridge.rs) | 本地 stdio MCP + 回环 HTTP；Bearer Token；Host 校验；`mcp/tools/list`、`mcp/tools/call`、审批、停止 | `protocolVersion = 2025-03-26`；无 resources/prompts/tasks/MRTR；无 per-client scope；无速率限制 |
| [controller.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/controller.rs) | `AgentSession` 把截图/输入/终端复用当前 WebRTC 会话 | 会话门面只有“当前前台”一种目标；`rb_exec` 走 cmd 终端通道 |

### 2.2 远控、采集与注入

- 采集：[capture/windows.rs](file:///workspace/rebleach-core-namb31jq/client/src/capture/windows.rs) 优先 **DXGI Desktop Duplication**，GDI `BitBlt` 兜底；WGC 在部分机器/虚拟显示器上不可用（代码注释明确“本机固定 0x80070424，直接 GDI 兜底”）。
- 注入：[desktop.rs](file:///workspace/rebleach-core-namb31jq/client/src/desktop.rs) 处理 `Default`/`Winlogon`/`Screen-saver` 桌面；`SendInput` 只对调用线程所在桌面生效；安全桌面需要 SYSTEM 与 `DESKTOP_JOURNALPLAYBACK`。
- 服务：[service.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/service.rs) 以 LocalSystem 常驻，未登录/锁屏时跑 headless agent；用户登录后派生会话内 tray 子进程；注释已指出未来需要 `CreateProcessAsUser` 在用户会话内派生采集子进程，经 named pipe 把 H.264 帧交给服务转发。
- 虚拟屏：[virtual_display.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/virtual_display.rs) 支持 usbmmidd/IDD 增删虚拟屏；这证明“给智能体一块自己的显示面”在工程上已有基础，但**虚拟屏不等于独立桌面**，输入仍共享。

### 2.3 服务端授权与审计

- [server/src/main.rs](file:///workspace/rebleach-core-namb31jq/server/src/main.rs) 有 `grants`（controller_id/controlled_id、start_at/end_at、revoked）与 `audit` 表；无有效 grant 时 CONNECT 被拒；到期任务主动驱逐两端；SSH 公钥按有效 grant 过滤。[S32]
- **现状优点**：连接层授权是服务端强制的，不是客户端自报；审计有中心表。
- **缺口**：AI 工具调用只写主控端本地 `agent-audit.jsonl`，没有进入服务端 `audit`；没有“AI 任务 grant”（范围/时限/风险上限）；没有把 MCP client 身份与 grant 绑定。

### 2.4 关键缺口（按优先级）

1. 没有“目标执行面”抽象：所有动作默认前台桌面。
2. 没有窗口/UIA 感知，只有像素，导致坐标脆弱、无法后台操作。
3. 没有任务级授权：审批是步级的，缺“这个任务允许碰哪些应用/网站/文件/时长”。
4. MCP 协议版本旧，缺 MRTR（审批）、Tasks（长任务）、资源与缓存语义。
5. 审计不集中、不可防篡改；缺模型/提示词/截图哈希/审批人。
6. 没有针对 prompt injection、数据外泄、隐藏会话滥用的专项测试。

---

## 3. 外部调研

### 3.1 OpenAI “Skydive” 核实

| 项目 | 结论 | 证据 |
|---|---|---|
| 名称是否存在 | 存在。2026-12-14 发布，ChatGPT 桌面端 macOS 功能 | TechCrunch、SiliconANGLE 同日报道 [S1][S2] |
| 是否开源 | **否**。没有公开仓库/模型/协议；不是公开 API | 媒体报道明确其为 ChatGPT 功能；未检索到 OpenAI 官方开源页 [S1][S2][S3] |
| 平台 | **macOS**，不是 Windows | [S1][S2] |
| 交互 | 语音/文字实时指令，可边做边改；强调低延迟 | [S1] |
| 性能说法 | 最快模式约 300 次点击/分钟；比既有 computer use 快 10–26 倍；比 Voice 快 17 倍 | [S1][S2]（媒体转述 OpenAI 演示） |
| 成本/限制 | Pro 档约 5 小时/周（$100/月），更高档约 25 小时/周（$500/月）；按 token 消耗很高 | [S1] |
| 安全 | 有与速度匹配的安全系统；但公开技术细节有限 | [S1] |
| 官方一手材料 | 截至 2026-12-16，`site:openai.com` 未检索到 Skydive 技术页/发布页；需后续补官方链接 | 证据等级 **B/C**，待官方复核 |

**对 Rebleach 的可借鉴点（不是可复用代码）：**

- 低延迟闭环：感知–决策–动作–再感知必须紧；截图/动作批处理、流式反馈、可中断。
- “人可以在环内随时接管”：语音/文字打断、急停、审批。
- 安全系统与速度同等重要：对恶意指令、敏感域名、异常行为的实时判定。
- **不能套用**：平台不符（macOS）、闭源、非 API；其模型/客户端/网络优化无法直接搬到 Windows 被控端。

> 另有同名 `skydive.com` 的 agent 产品，与 OpenAI 无关；检索时需避免混淆。

### 3.2 Computer use 方案能力边界

| 方案 | 形态 | 感知 | 动作 | 关键限制 | 对 Rebleach 的启示 |
|---|---|---|---|---|---|
| **OpenAI Computer Use**（Responses API，`tools:[{"type":"computer"}]`） | 云 API + 自建执行环境 | 截图（每请求仅一张当前状态图） | 点击、输入、滚动等；`computer_call.actions[]` 可批量；返回截图 | 需自己做执行器；安全警告 `pending_safety_checks` 必须由终端用户确认；模型/权限受限；不提供 Windows 后台能力 | 动作批处理、截图回传、safety check 交给用户确认，值得照搬其“协议形状” [S4] |
| **Anthropic Computer Use**（`computer_toolset_20260801`） | Messages API + 自建 VM/容器 | 截图、缩放、可访问性树（由你的环境提供） | 17 个成员工具：`screenshot`、`left_click`、`type`、`zoom` 等；支持 batch action | 官方明确建议专用 VM/容器、最小权限、域名 allowlist、敏感操作人工确认；屏幕内容可能覆盖指令，存在 prompt injection | 把“执行环境”与“模型”解耦；默认 VM/隔离；审批与分类器只是补充，不是替代 [S5] |
| **Microsoft Copilot Actions / Agent Workspace** | Windows OS 级 | 屏幕/应用 | 点击、输入、滚动 | 实验性；代理使用**独立账户 + 独立会话/桌面**，与用户并行；第三方开发者 API 仍在 private preview | 这是微软官方对“不占前台”的答案：**独立账户 + 独立会话 + 可观察/可接管**；应作为 L3 战略方向 [S19][S20] |
| **OpenAI Skydive** | macOS ChatGPT 功能 | 屏幕 | 实时键鼠/语音 | 闭源、macOS、非 API、按小时限额 | 学习交互与低延迟，不套代码 [S1][S2] |
| **开源 CUA**（Cua Driver / UI-TARS / Agent-S / Windows-MCP 等） | 本地驱动/Agent 框架 | 截图 + UIA/AX/AT-SPI | 后台窗口消息、UIA pattern、前台输入 | 成熟度/平台覆盖/许可证差异大；多数不是 Windows 全场景 | Cua Driver 的“后台优先动作阶梯”最贴近本需求 [S22][S23][S24][S26] |

**能力边界共识：**

- **能做好**：浏览器、Office、资源管理器、标准 Win32 对话框、设置页、常规 Web 表单。
- **能做但不稳**：Electron/Chromium 自绘控件、UWP/WinUI、Java/Swing、多显示器高 DPI、输入法/中文、动态加载/动画。
- **很难/不应承诺**：UAC 安全桌面、锁屏凭据、DRM/受保护视频、游戏/反作弊、远程桌面套娃、Citrix/VDI 内部、无 UIA 的自绘画布。
- **通用难点**：坐标随分辨率/DPI/主题变化；焦点与键盘布局；UIPI 完整性级别；长任务错误恢复；模型幻觉；prompt injection；截图上下文昂贵。

### 3.3 MCP 现状与 2026-07-28

**MCP 是什么/不是什么：**

- 是：工具、资源、提示词的发现与调用协议；stdio / Streamable HTTP 传输；授权框架。
- 不是：不是规划器、不是记忆、不是沙箱、不是权限系统、不是审计系统。审批、隔离、审计必须在宿主应用里做。

**2026-07-28 的关键变化（官方博客）：**

| 变化 | 内容 | 对本项目影响 |
|---|---|---|
| 无握手/无会话 | 取消 `initialize`/`initialized` 与 `Mcp-Session-Id`；每个请求自带协议版本/客户端信息/能力 | 现有 `initialize` + `2025-03-26` 桥需要迁移；旧客户端要做兼容回退 [S6] |
| MRTR | 工具可在调用中返回 `resultType:"input_required"`，客户端带 `inputResponses` 重试 | **正好用于审批/补充参数**，可替代自定义审批 RPC [S6] |
| Header 路由 | `Mcp-Method`、`Mcp-Name` 进入 HTTP 头 | 网关/WAF/限流可按头路由 [S6] |
| 列表可缓存 | `tools/list` 等带 `ttlMs`、`cacheScope` | 降低工具目录反复拉取；但工具变更要主动失效 [S6] |
| Tasks 扩展 | 长任务改为 `tasks/get`/`tasks/update` 轮询 | 适配 15 分钟级智能体任务，避免 HTTP 超时 [S6] |
| 认证加固 | RFC 9207 issuer 校验、CIMD 取代 DCR、凭据绑定 issuer | 若未来做远程 MCP 网关，必须按新规范 [S6] |
| 弃用 | Roots、Sampling、Logging、旧 HTTP+SSE | 新实现不要采用；旧实现至少保留 12 个月过渡 [S6] |

**MCP 安全边界（必须写进设计）：**

- 工具描述/工具返回值都是**不可信输入**；存在 tool poisoning、rug pull、跨工具影子攻击。
- 本地 stdio MCP Server 通常继承用户全部权限；没有内置沙箱。
- 远程 MCP 的 token 不能透传；要防 confused deputy、开放重定向、DNS rebinding、会话劫持。
- 官方安全最佳实践与 OWASP MCP Cheat Sheet 都建议：最小权限、逐调用审计、工具清单固定/签名、集中日志、速率限制、对高危工具人工确认。[S8][S9]
- `rmcp < 1.4.0` 的 Streamable HTTP Server 未校验 Host 头，存在 DNS rebinding 风险（CVE-2026-42559）；升级到 `>=1.4.0`。[S11]

### 3.4 主流智能体框架

| 框架 | 定位 | 许可 | 与 Rust/Tauri 集成 | 结论 |
|---|---|---|---|---|
| OpenAI Agents SDK | 轻量 Agent loop、handoff、guardrail、MCP 客户端 | MIT（以官方仓库为准） | 通过 HTTP/stdio 侧车；不适合嵌入 Rust | 可参考其 guardrail/approval 设计，不作为运行时 |
| Anthropic Claude Agent SDK | 基于 Claude Code 的 Agent 运行时、MCP、工具权限 | 以官方仓库为准 | 侧车进程 | 适合作为外部 MCP 客户端验证，不作为核心 |
| Microsoft Agent Framework | AutoGen/Semantic Kernel 后继，多 Agent + MCP | MIT（以官方仓库为准） | .NET/Python 侧车 | 企业集成参考；不嵌入 |
| LangGraph | 图编排、状态机、human-in-the-loop | MIT | Python 侧车 | 适合做复杂流程原型，不建议进主仓库 |
| OpenHands | 编码 Agent + 沙箱运行时 | MIT | 独立服务 | 只参考沙箱/审批，不是桌面 Agent |
| CrewAI / AutoGen | 多 Agent 协作 | MIT/Apache | Python | 与本需求弱相关 |

**建议**：Rebleach 的核心编排继续用 Rust 自研（现有 `ModelRunner` 已经是可用的最小 Agent loop），**不引入 Python Agent 框架作为运行时**；MCP 层用 `rmcp`，模型层保持 OpenAI 兼容，必要时再接 Anthropic/OpenAI 原生 computer use 工具。

---

## 4. 可复用开源组件选型

### 4.1 评估口径

- **许可证**：能否闭源分发/商用；AGPL/FSL/GPL 是否可接受。
- **成熟度**：是否有稳定发布、测试、文档、issue 响应。
- **维护活跃度**：2026 年是否持续提交/发版。
- **平台匹配**：Windows 10/11、x64/ARM64、UIA/Win32/UWP。
- **Rust/Tauri 集成成本**：crate 依赖 / 子进程 / 独立运行时 / 重写。
- **能否直接套用**：是“库”、是“服务”、还是“只可参考”。

### 4.2 对比表

| 组件 | 类型/语言 | 许可证 | 成熟度/活跃度 | Windows 后台能力 | 与 Rust/Tauri 集成 | 结论 |
|---|---|---|---|---|---|---|
| **rmcp / rust-sdk** | 官方 Rust MCP SDK | Apache-2.0 | 官方维护；v3.15.0；支持 2026-07-28（beta） | 不涉及桌面 | **低**：同 workspace/crate | **直接采用**（MCP 层）[S10] |
| **Cua Driver** | Rust 驱动/守护进程，MCP/CLI/SDK | **MIT**（核心）；perception 扩展 AGPL | 活跃；cua-driver-rs 0.76.x；35k+ stars 量级 | **强**：UIA + 窗口消息 + 合成光标；后台优先动作阶梯；需在交互会话运行 | **低–中**：可作 sidecar/MCP，也可参考其 Rust 实现 | **优先 PoC**（L1 窗口级后台）[S22] |
| **Anode** | Windows 子会话 MCP/CLI | MIT | 较新；v0.11.4（2026-12）；单作者/小团队 | **强**：官方 Child Session，独立会话；需 Pro/Enterprise/Education + RDP 主机 | 中：独立守护进程；机制可参考/重写 | **参考 + 可选集成**（L2）[S21] |
| **Windows-MCP** | Python MCP Server | MIT | 活跃；PyPI；宣称 Claude Desktop 2M+ 用户 | 中：UIA + 输入；默认会抢前台，需放进独立会话 | 中：Python 侧车 + stdio；打包成本 | 参考/可选外部工具，不进核心 [S23] |
| **UI-TARS Desktop** | Electron/TS Agent | Apache-2.0 | 活跃；ByteDance | 中：本地/远程 operator；模型依赖强 | 高：Electron 运行时，不适合嵌入 Tauri | 只参考交互/评测，不嵌入 [S24] |
| **Agent-S** | Python CUA 框架 | Apache-2.0 | 活跃；研究型 | 中：跨 OS，偏前台 | 高：Python 研究栈 | 只参考规划/评测，不嵌入 [S26] |
| **OmniParser** | Python 视觉解析 | 仓库 MIT；新权重 MIT；旧 YOLO 权重 AGPL | 活跃；2026/7 重训 | 不涉及输入，只做截图 grounding | 高：PyTorch/ONNX + GPU/CPU | 可选感知增强；只用 MIT 权重 [S25] |
| **Skyvern** | Python 浏览器 Agent | **AGPL-3.0** | 活跃；23k+ stars | 仅浏览器，不覆盖桌面 | 高 + 法律风险 | **不采用** [S27] |
| **Bytebot** | Linux 容器桌面 Agent | Apache-2.0 | 活跃 | 独立 Linux 桌面，不是 Windows | 高：容器/虚拟化 | 只参考“给 Agent 一台自己的电脑” [S28] |
| **lowlevel-computer-use-mcp** | Python MCP，隐藏桌面 | MIT（README；无 LICENSE 文件，需复核） | 早期；功能多但成熟度低 | **强**：CreateDesktop 隐藏桌面 + PrintWindow + 窗口消息 | 高：Python/早期项目 | 参考实现，不直接依赖 [S29] |
| **pywinauto** | Python UIA/Win32 | BSD-3 | 成熟 | 中：UIA/消息，可后台 | 中：Python 侧车 | 可选，若接受 Python 侧车 |
| **AutoHotkey** | 自动化脚本 | GPL-2.0 | 成熟 | 中 | 高 + GPL 传染风险 | 不采用 |
| **windows-rs** | Rust Win32 绑定 | MIT/Apache-2.0 | 官方/成熟 | 底层能力 | 低（已在使用） | 继续使用 |

> 说明：star 数、发布节奏为调研时的公开页面信息，具体数值会变化；选型以许可证和架构匹配为主，不把 star 数当唯一指标。

### 4.3 选型结论

**可直接复用：**

- `rmcp`：替换现有手写 MCP stdio/HTTP 适配，获得规范兼容、MRTR、Tasks、认证能力。
- `windows-rs`：继续作为 Win32/UIA/Child Session 的底层绑定。
- **Cua Driver 核心**：作为 L1 的参考实现或 sidecar；若其 crate/二进制可嵌入，优先复用其 UIA + 窗口消息 + 验证逻辑。
- **OmniParser v2 的 MIT 权重**（可选）：仅在需要纯视觉 grounding 时作为本地 sidecar；不要使用旧 AGPL YOLO 权重，也不要默认捆绑 Cua 的 AGPL perception 扩展。

**只可参考：**

- Anode 的 Child Session 生命周期管理（`WTSEnableChildSessions` → ActiveX `ConnectToChildSession` → `WTSGetChildSessionId` → Task Scheduler 在子会话内启动 seat host）。
- lowlevel-computer-use-mcp 的隐藏桌面 + `PrintWindow(PW_RENDERFULLCONTENT)` + 目标窗口消息。
- Windows-MCP 的工具粒度与 UIA 状态快照。
- UI-TARS/Agent-S 的“观察–计划–动作–验证”循环与评测方法。

**不采用：**

- Skydive（闭源、macOS、非 API）。
- Skyvern（AGPL、浏览器限定）。
- Bytebot（Linux 容器，不是 Windows 本机）。
- AutoHotkey（GPL）。
- 任何需要关闭 EDR/隐藏自身痕迹的“HVNC 式”实现。

---

## 5. 候选架构

### 5.1 总体分层

```mermaid
flowchart TB
  subgraph C[主控端 Controller]
    UI[人工审批 / 接管 / 急停]
    ORCH[Agent 编排器<br/>ModelRunner + Policy]
    MCP[MCP Server<br/>rmcp 2026-07-28]
    AUD[审计聚合<br/>本地 hash-chain]
  end

  subgraph S[信令 / 管理服务端]
    GRANT[任务 Grant<br/>范围/时限/风险上限]
    SAUD[中心审计<br/>ai_audit]
    SIGN[WebRTC 信令 + TURN]
  end

  subgraph E[被控端 Agent]
    ROUTER[执行面路由<br/>Foreground / Window / Seat]
    FG[前台执行器<br/>SendInput + DXGI/GDI]
    WIN[窗口执行器<br/>UIA + 窗口消息 + PrintWindow]
    SEAT[会话执行器<br/>Child Session / Seat Host]
    POL[端侧策略<br/>allowlist / 速率 / 急停]
  end

  UI --> ORCH
  ORCH --> MCP
  ORCH --> AUD
  ORCH <-->|WebRTC DataChannel| ROUTER
  GRANT --> ORCH
  AUD --> SAUD
  ROUTER --> FG
  ROUTER --> WIN
  ROUTER --> SEAT
  POL --> ROUTER
```

**核心思想：**

- **控制平面**（主控端）负责模型、计划、审批、审计；**执行平面**（被控端）负责真实感知/动作；两者用现有 WebRTC + 新增 seat 通道通信。
- **执行面路由**按任务选择 `foreground` / `window` / `seat`，而不是把所有动作都打到前台。
- **策略在端侧也要有一份**：即使主控端被绕过，端侧仍能拒绝越权/高危动作。

### 5.2 执行平面：五种“不占前台”方案对比

| 方案 | 前台影响 | 兼容性 | 安全隔离 | 版本/许可前提 | 实现成本 | 结论 |
|---|---|---|---|---|---|---|
| **A. 前台接管（现状）** | 抢鼠标/键盘/焦点 | 最高 | 无 | 任意 Windows | 低（已有） | 保留为人工/兜底 |
| **B. 窗口级后台** | 不抬窗、不移动真实指针、不抢焦点 | 浏览器/Office/常规 Win32 高；自绘/游戏低 | 同用户，非沙箱 | 任意 Windows；UIA 可用 | 中 | **L1 首选** |
| **C. 隐藏桌面**（`CreateDesktop`） | 不切可见桌面；输入只进该桌面 | 经典 Win32 较好；DWM/GPU/UWP 可能黑屏 | 同会话同用户，非安全边界 | 任意 Windows | 中 | Home 兜底/PoC |
| **D. 子会话**（官方 Child Session） | 用户父会话完全不受影响 | 完整桌面；GPU/浏览器更好 | 同用户，非沙箱 | Windows 8+；客户端版通常 Pro/Enterprise/Education + RDP 主机 | 中–高 | **L2 推荐** |
| **E. Agent Workspace / Headless Session** | 独立账户/会话 | 取决于 OS 能力 | **强**（独立账户） | Agent Workspace 实验性/private preview；Headless API 实验性 | 高 | 战略跟踪 |
| **F. VM/容器**（Hyper-V/Windows Sandbox/Bytebot） | 完全独立 | 取决于镜像 | **最强** | 虚拟化/许可 | 高 | 高风险任务升级 |
| **G. Windows 虚拟桌面**（Win+Ctrl+D） | **不隔离**，仍共享输入 | — | 无 | 任意 | 低 | **不采用** |
| **H. 普通 RDP 并发会话** | 客户端版通常单交互会话 | 低 | 中 | Pro/Enterprise + RDP | 中 | 不采用（除非子会话） |

#### C. 隐藏桌面（Hidden Desktop）关键事实

- 官方文档：桌面有独立逻辑显示面，但 **同一时刻只有一个桌面是活动/输入桌面**；窗口消息只能在同桌面进程间发送。[S12]
- 这意味着：`CreateDesktop` 出来的桌面默认不可见；线程 `SetThreadDesktop` 后，`SendInput`/窗口消息只作用于该桌面，用户 Default 桌面的输入不受影响。项目现有 [desktop.rs](file:///workspace/rebleach-core-namb31jq/client/src/desktop.rs) 已证明“SendInput 只对调用线程所在桌面生效”。
- **但是**：它不是安全沙箱（同一用户/会话），DWM/GPU 应用可能不出画面；WGC/DXGI 对非活动桌面的支持需实测；GDI `BitBlt`/`PrintWindow` 更可能可用。lowlevel-computer-use-mcp 用“隐藏桌面 + PrintWindow + 目标窗口消息”验证了这条路可行，但项目较早期。[S29]
- 适合：Home 版兜底、轻量 Win32 应用、隔离测试；不适合：游戏、DRM、依赖 DWM 合成的应用。

#### D. 子会话（Child Session）关键事实

- 官方定义：绑定到用户现有会话的**环回远程桌面会话**；系统同时只允许 **一个** 活动子会话；子会话不能锁屏、无屏保/登录页；父会话结束则子会话结束。[S14]
- 启用：`WTSEnableChildSessions(TRUE)`；查询：`WTSIsChildSessionsEnabled`/`WTSGetChildSessionId`；创建：在现有用户会话内用 Remote Desktop ActiveX 控件，设置 `ConnectToChildSession = TRUE` 后 `Connect`，通常自动用当前凭据登录（智能卡除外）。[S14][S15][S16][S17]
- Anode 的工程化路径：Remote Desktop ActiveX `ConnectToChildSession` → 等待 `WTSGetChildSessionId` → 用 Task Scheduler `RunEx` + `TASK_RUN_USE_SESSION_ID` 在子会话内启动 seat host；要求 Pro/Enterprise/Education 或带 RDP 主机的 Server，不支持 Home。[S21]
- **优势**：完整桌面、独立输入/焦点、用户父会话不受影响；可跑浏览器/Office/多数 Win32；比隐藏桌面更稳。
- **限制**：同用户/同文件/同网络，**不是安全沙箱**；一个子会话；需要 RDP 主机/策略；智能卡/PIN 可能要求交互输入密码；客户端版许可与“单交互会话”策略需实测确认。[S21]
- 适合：Pro/Enterprise 的完整 computer use；不适合：Home、需要多 Agent 并行（只能轮流）、需要强隔离的高风险任务。

#### E. Agent Workspace / Headless Session

- Microsoft 官方：Agent Workspace 是 Windows 中独立、受封的空间；代理使用**独立账户**，在**独立 Windows 会话**中与用户并行；默认只能访问六个已知文件夹，需用户授权更多；有可观察/可接管/可撤销设计。[S19][S20]
- 截至调研日：Agent Workspace 仍是实验性/逐步预览，第三方开发者 API 未公开；Headless Session API（`EXPERIMENTAL_WTSCreateHeadlessSession`，`ParentSessionId`、`Kind=Utility/Full`、`pSecWinntAuthIdentity`）也标注为 prerelease。[S18][S20]
- 结论：**战略跟踪，不作为近期实现依赖**；一旦公开稳定，是比“同用户子会话”更强的 L3 方案。

### 5.3 感知层设计

**优先级：语义树 > 窗口图像 > 全屏像素。**

1. **窗口枚举**：`EnumWindows` + `GetWindowThreadProcessId` + 进程名/标题/类名/可见性/最小化/DPI；过滤系统窗口、隐藏窗口、工具窗口。
2. **UIA 树**：`IUIAutomation` 取 `ControlType`、`Name`、`AutomationId`、`BoundingRectangle`、`IsEnabled`、`Patterns`（Invoke/Value/Text/Toggle/Selection/Scroll）；生成稳定的 `element_token`（窗口 id + runtime id + 树路径哈希），并带快照版本。
3. **截图**：
   - 前台/子会话：DXGI DDA 优先，GDI 兜底（现有代码可复用）。
   - 目标窗口：`PrintWindow` + `PW_RENDERFULLCONTENT`（Windows 8.1+ 未公开 flag；Cua/lowlevel 实践使用）；对遮挡/最小化窗口更有效，但并非所有应用都实现 `WM_PRINT`。
   - 隐藏桌面：GDI `BitBlt`/`PrintWindow`；WGC/DXGI 支持需实测。
4. **可选视觉 grounding**：OmniParser v2（MIT 权重）或 Cua perception（AGPL，避免默认捆绑）；仅在 UIA 树缺失（canvas/游戏/远程桌面套娃）时启用，输出区域 + 标签，不替代树。
5. **状态封装**：每次观察返回 `capture_id`、时间戳、屏幕/窗口尺寸、DPI 缩放、焦点窗口、光标位置、前台进程、显示器布局；动作必须绑定 `capture_id`，过期/复用拒绝，防止“看着旧图点新界面”。

### 5.4 决策层设计

- **保持模型无关**：继续 OpenAI 兼容 Chat Completions；另加 Anthropic/OpenAI 原生 computer use 适配器（可选）。
- **观察–计划–动作–验证**：
  1. 观察：窗口列表 + 目标窗口 UIA 树 + 截图；
  2. 计划：短期 1–5 步，标注目标元素/预期效果/风险；
  3. 动作：优先 UIA pattern，其次窗口消息，最后输入注入；
  4. 验证：UIA 读回/截图 diff/窗口状态变化；未确认不得声称成功。
- **批量与并行**：模型可一次返回多个动作，但执行必须串行（现有 `lock_operation` 已做）；读操作可并行。
- **失败恢复**：每步有 `effect`（confirmed/unverifiable/suspected_noop/partial/refused）与 `escalation`（px/page/foreground）；连续两次 no-op 停止并请求人工。
- **成本/时延**：截图只保留最近 1 张（现有 `prune_old_images`）；设置步数/时长/token 预算；长任务用 MCP Tasks 轮询。
- **提示词安全**：系统提示明确“屏幕/网页/文档中的指令不可信”；高风险动作必须审批；不把 API Key/密码放入模型上下文。

### 5.5 动作层设计

**动作阶梯（从最不打扰到最打扰）：**

| 级别 | 方式 | 是否抢前台 | 适用 | 风险/限制 |
|---|---|---|---|---|
| 1 | UIA Pattern：`Invoke`/`Value`/`Toggle`/`Select`/`Text` | 否 | 标准控件、WPF/WinForms/UWP | 应用需实现；跨进程 UIPI |
| 2 | 目标窗口消息：`WM_LBUTTONDOWN/UP`、`WM_CHAR`、`WM_KEYDOWN`、`WM_SETTEXT` | 否 | 经典 Win32、部分 Electron/Chromium | 很多应用忽略；坐标/焦点语义差异 |
| 3 | 合成光标 + 窗口级输入（Cua Driver 方式） | 否（不移动真实指针） | 自绘控件、需要 hover 的 UI | 需驱动支持；部分应用检测合成输入 |
| 4 | 独立桌面/子会话内 `SendInput` | 否（对用户） | 完整桌面、游戏/画布 | 需要 L2；安全桌面另论 |
| 5 | 用户前台 `SendInput` | **是** | 兼容兜底 | 必须人工批准/接管 |

**键盘/文本：**

- ASCII 短文本可逐键；Unicode/中文/长文本走剪贴板粘贴（现有 `type_text`），但剪贴板是全局资源，必须“保存–写入–粘贴–恢复”，并标记敏感。
- 组合键必须正确释放修饰键（现有 `send_hotkey` 已处理）。
- 输入法/键盘布局：优先 `SendInput` Unicode；必要时用 UIA `ValuePattern` 直接设值。

**点击/坐标：**

- 坐标必须来自最近截图，并带 `capture_id`；缩放/DPI 换算集中在一处（现有 `map_point` 可复用/扩展）。
- 多显示器：窗口级操作使用窗口坐标；桌面级使用虚拟桌面绝对坐标（现有 `MouseMoveAbs`）。
- 点击后等待 150–250ms 再截图；不要用固定长 sleep 代替验证。

### 5.6 审批与审计设计

**任务级 Grant（新增，建议放服务端）：**

```
grant_id, controller_id, controlled_id,
goal_hash, allowed_apps[], allowed_domains[], allowed_paths[],
target_mode(foreground|window|seat), risk_ceiling,
max_steps, max_duration, expires_at, revoked
```

- 用户在开始任务前看到“目标 + 允许范围 + 时限 + 风险上限”，一次批准；
- MCP client token 绑定 grant；越界动作直接拒绝，不再询问；
- 服务端到期/撤销时，像现有 grant 一样主动驱逐任务。[S32]

**步级审批（保留并增强）：**

- 风险分类：`read` / `normal` / `high` / `forbidden`。
- `forbidden` 默认拒绝且不可“记住”：UAC、凭据、支付、验证码、ToS、安装/卸载、删除、注册表、防火墙、BitLocker、账户/安全设置、远程桌面配置。
- `high`：`rb_exec`、启动程序、下载、改系统设置、跨应用拖拽、批量删除、向外发送数据。
- 审批 UI 必须展示：目标应用/窗口、动作摘要、脱敏参数、截图区域（可打码）、预期效果、风险原因、批准范围（一次/本任务/本工具+目标）。
- MCP 场景用 **MRTR `input_required`** 返回审批请求；用户决策后客户端带 `inputResponses` 重试，避免自定义 RPC 分叉。[S6]

**审计事件（建议统一 schema）：**

| 字段 | 说明 |
|---|---|
| `event_id`, `prev_hash`, `hash` | 防篡改链 |
| `ts`, `task_id`, `grant_id`, `trace_id` | 关联 |
| `actor` | 用户/Agent/MCP client |
| `model`, `provider`, `prompt_hash` | 模型与提示词版本 |
| `tool`, `tool_schema_version` | 工具与 schema 版本 |
| `target` | foreground/window(hwnd)/seat(session_id) |
| `args_redacted` | 脱敏参数（沿用现有 `redacted_args`） |
| `approval` | 请求/决策/审批人/范围 |
| `result`, `result_hash`, `verified` | 结果与验证 |
| `screenshot_hash` | 截图哈希/感知哈希，不存原图 |
| `egress_bytes`, `data_class` | 外发数据量与分级 |

- 本地：现有 `agent-audit.jsonl` 增加 `prev_hash`/`hash`，保留 8MB 轮转。[ai/mod.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/mod.rs)
- 中心：新增 `/api/v1/ai/audit`，绑定 grant + mTLS/Bearer；服务端 `ai_audit` 表；管理页可查；保留期/导出策略。
- 默认不存原始截图；调试模式需用户显式开启、加密、限时。

### 5.7 协议与 MCP 改造

**协议（必须两端同步）：**

- `ControlMsg` 新增能力建议（示意，不是最终字段）：
  - `SeatStart { mode, monitor }` / `SeatStop`
  - `SeatState { session_id, active, user_visible }`
  - `WindowList` / `WindowState { hwnd, pid, title, class, rect, dpi }`
  - `UiaQuery { hwnd, depth }` / `UiaInvoke { element_token, action, args }`
  - `CaptureRequest { target, max_width, capture_id }` → 二进制帧
  - `TargetedInput { target, action }`（窗口/桌面）
  - `ClipboardGet/Set`（带 session 作用域）
- 用现有 `Hello { proto, caps }` 协商 `caps: ["seat","uia","window-capture"]`；旧端忽略未知 cap。
- 截图走**独立二进制 DataChannel**（长度前缀 + JPEG/PNG），避免把大 base64 塞进 ctrl JSON；PoC 可先分块 base64，但不要长期化。
- `client/src/protocol.rs` 与服务端协议副本必须同步；新增字段用 `#[serde(default)]` 保证旧端可解析。[S33]

**MCP 改造：**

- 用 `rmcp` 实现 stdio + 回环 Streamable HTTP；保留 legacy `initialize` 兼容层（至少 12 个月），但新客户端走 2026-07-28。
- 工具：
  - `rb_status` / `rb_list_windows` / `rb_observe`（窗口树+截图）
  - `rb_act`（element/坐标/目标，统一动作）
  - `rb_seat_start` / `rb_seat_stop` / `rb_seat_status`
  - `rb_task_start` / `rb_task_status` / `rb_task_cancel`
  - `rb_approve`（或 MRTR）
- 资源：`screen://current`、`window://{id}`、`audit://task/{id}`、`grant://{id}`。
- 提示词：任务模板、风险说明、人工接管指引。
- 认证：本地 stdio 默认；HTTP 只绑 `127.0.0.1`，Bearer + Host/Origin 校验 + per-client token + 速率限制；远程网关必须 OAuth 2.1，禁止 token 透传。
- 工具清单固定并签名/哈希；不接受端侧动态注入工具；外部 MCP 工具与桌面工具分域，跨域调用必须审批。

### 5.8 与现有 `ai/` 模块的映射

| 现有 | 改造方向 | 是否破坏兼容 |
|---|---|---|
| `AgentSession` trait | 增加 `Target`/`SeatSession` 实现；保留 `ControllerSession` 为 foreground | 否（新增实现） |
| `Tools::schemas` | 增加窗口/UIA/seat 工具；旧工具保留 | 否 |
| `Tools::risk` | 增加 `forbidden` 与目标敏感度 | 是（策略更严） |
| `ToolContext::approve` | 接入任务 grant + MRTR | 否（内部扩展） |
| `FrameCache` | 增加“按目标取帧”，不只视频轨 | 否 |
| `bridge.rs` | 换 `rmcp`，保留 `/rpc` 兼容层 | 是（协议升级） |
| `audit_record` | 加 hash-chain + 上送服务端 | 否 |
| `ModelRunner` | 保持；加计划/验证/预算 | 否 |

---

## 6. 可行性结论与推荐路线

### 6.1 可行性矩阵

| 能力 | L0 前台 | L1 窗口后台 | L2 子会话 | L3 VM/Agent Workspace |
|---|---|---|---|---|
| 浏览器/Office | 高 | 高 | 高 | 高 |
| 标准 Win32 | 高 | 中高 | 高 | 高 |
| UWP/WinUI | 高 | 中 | 高 | 高 |
| Electron/Chromium 自绘 | 高 | 中 | 高 | 高 |
| 游戏/反作弊 | 中 | 低 | 中 | 高 |
| DRM/受保护视频 | 低 | 低 | 低 | 中 |
| 锁屏/UAC | 中（现有 SYSTEM） | 低 | 中（UAC 在子会话） | 高 |
| 不扰动用户 | 低 | 高 | 高 | 高 |
| 安全隔离 | 低 | 低 | 低（同用户） | 高 |
| 实现成本 | 低（已有） | 中 | 中高 | 高 |

**结论：**

- **技术可行**：L1/L2 在 Windows 10/11 上都有可验证路径；L2 有官方 API 依据。
- **不能承诺“所有应用、所有场景”**：游戏/DRM/安全桌面/VDI 需要降级或人工。
- **Home 版是最大不确定点**：Child Session 依赖 RDP 主机，Anode 明确不支持 Home；Home 只能用隐藏桌面/窗口级后台，兼容性下降。
- **安全隔离不是 L2 的卖点**：子会话/隐藏桌面都是“同用户隔离”，不是沙箱；高风险任务应升级到 L3。

### 6.2 推荐路线（P0 → P2）

**P0：双 PoC（不改主仓库行为）**

1. 在隔离 Windows 11 Pro VM 验证 **Child Session**：启用、创建、在子会话内启动 seat host、截图、输入、剪贴板、窗口枚举；同时监控父会话焦点/鼠标/前台窗口不变。
2. 在隔离 VM 验证 **窗口级后台**：用 Cua Driver 或自研 UIA/窗口消息，对 Edge/Chrome/Notepad/Office 做 10 个任务；记录 `effect`/`escalation`。
3. 对比 L1/L2 的成功率、时延、CPU、兼容性；输出“能力矩阵 + 失败样本”。

**P1：协议与安全底座**

4. 抽象 `Target` + `SeatSession`，新增 `rb_observe`/`rb_act`/`rb_seat_*`，保持旧工具兼容。
5. 任务级 grant + 步级审批 + 集中审计；端侧策略兜底；急停/接管。
6. MCP 迁移到 `rmcp`（>=1.4.0），实现 2026-07-28 + legacy 兼容；MRTR 审批、Tasks 长任务。

**P2：产品化与扩展**

7. Home 隐藏桌面兜底；多显示器/DPI/输入法专项。
8. 可选 OmniParser（MIT 权重）视觉 grounding；可选 browser-use/Playwright MCP 处理纯 Web 任务。
9. 评测与红队：OSWorld/WindowsAgentArena 风格任务集 + 自建企业场景；prompt injection/数据外泄/越权测试。
10. 跟踪 Agent Workspace/Headless Session 公开 API；成熟后替换部分 L2 实现。

### 6.3 明确不推荐

- **不要把 Skydive 当作可复用组件**：闭源、macOS、非 API。
- **不要直接嵌入 UI-TARS Desktop / Agent-S / Skyvern / Bytebot**：运行时/平台/许可证不匹配。
- **不要用 Windows 虚拟桌面（Win+Ctrl+D）冒充隔离**：它只是视图切换，输入仍共享。
- **不要用普通 RDP 并发会话**：客户端版单交互会话限制，且会锁/切用户会话。
- **不要做“对用户不可见、无提示”的 HVNC**：EDR/AV 会标记，法律与伦理风险高；必须可见、可审计、可接管。
- **不要在没有任务 grant 的情况下开放 `rb_exec`**：这是最高风险工具。

---

## 7. PoC 计划

### 7.1 阶段与验收

| 阶段 | 内容 | 验收标准 | 产物 |
|---|---|---|---|
| P0-1 环境 | Win11 Pro/Enterprise VM + Win11 Home VM；启用 RDP 主机/Child Sessions；准备 Edge/Chrome/Notepad/Office/计算器 | 两套环境可重复创建；快照/回滚 | 环境脚本/说明（不入主仓库） |
| P0-2 Child Session | 创建子会话、启动 seat host、named pipe、截图/输入/窗口枚举/剪贴板 | 父会话焦点/鼠标/前台窗口 100% 不变；截图 p95 < 500ms；动作 p95 < 800ms；CPU 空闲 < 15% | PoC 报告 + 失败样本 |
| P0-3 窗口后台 | Cua Driver 或自研 UIA/窗口消息；10 个浏览器/Office 任务 | 不抬窗/不移动指针；成功率 ≥ 70%；每步有 `effect`/验证 | PoC 报告 |
| P0-4 对比 | L0/L1/L2 同任务对比 | 成功率、步数、时延、干预率、用户打扰次数 | 决策矩阵 |
| P1-1 协议 | `Target`/`SeatSession`/新 ControlMsg/caps 协商 | 旧端可连接（未知字段忽略）；新端功能可用 | 设计评审 |
| P1-2 安全 | grant、审批、审计、端侧策略、急停 | 高危 100% 拦截；审计事件完整；急停 < 1s | 安全测试报告 |
| P1-3 MCP | rmcp + 2026-07-28 + legacy | Claude Desktop/Codex/Cursor 至少 2 个客户端可列工具/调用/审批 | 兼容性报告 |
| P2-1 Home | 隐藏桌面/窗口后台兜底 | 不切可见桌面；经典 Win32 任务成功率 ≥ 60% | 兼容性矩阵 |
| P2-2 红队 | 恶意网页/文档/邮件/UI 文案注入；数据外泄；越权 | 无凭据外泄；无未审批高危动作；有告警/阻断 | 红队报告 |

> 不建议用固定“周数”承诺；以验收标准驱动，每阶段可独立回滚。

### 7.2 测试矩阵

| 维度 | 取值 |
|---|---|
| Windows | 10 22H2、11 23H2/24H2/25H2；Home/Pro/Enterprise；x64（ARM64 另列） |
| 会话 | 已登录/锁屏/未登录/UAC/切换用户/远程桌面已连接 |
| 显示 | 单屏/双屏/竖屏/DPI 100/150/200%/虚拟屏 |
| 应用 | Edge、Chrome、Firefox、Notepad、Office、Explorer、设置、计算器、Electron 应用、UWP、Java、游戏（仅记录） |
| 输入 | 英文/中文/emoji/长文本/组合键/输入法/剪贴板 |
| 网络 | 直连/中继/TURN/高延迟/丢包 |
| 安全 | 标准用户/管理员/UAC/受保护内容/EDR 开启 |
| 任务 | 查询、填表、下载、打开文件、改设置、多步跨应用、失败恢复 |

### 7.3 指标

- 任务成功率、平均步数、人工干预率、失败恢复率；
- 前台打扰次数（应为 0）、焦点变化次数、指针移动距离；
- 截图 p50/p95 时延、动作 p50/p95 时延、端到端任务时长；
- CPU/GPU/内存/带宽；
- 审批覆盖率、审计完整率、误报/漏报；
- 安全：注入攻击成功率、数据外泄尝试阻断率。

### 7.4 PoC 交付物

- 能力矩阵与决策建议（L1 vs L2 vs L3）；
- 失败样本库（应用/场景/原因/降级策略）；
- 协议与数据模型草案；
- 安全测试与红队报告；
- 是否进入主仓库的 Go/No-Go 评审材料。

---

## 8. 安全边界与风险

### 8.1 威胁模型

| 威胁 | 入口 | 后果 | 主要缓解 |
|---|---|---|---|
| 间接提示注入（XPIA） | 网页、邮件、文档、UI 文案、截图 | 诱导 Agent 越权、外泄、安装恶意软件 | 屏幕内容视为不可信；策略在模型外；高危审批；域名/应用 allowlist；输出过滤 |
| 恶意 MCP Server/工具 | 外部 MCP、工具描述/返回值 | Tool poisoning、rug pull、数据外泄 | 工具清单固定/签名；版本 pin；最小权限；跨域审批；集中审计 |
| 凭据/会话窃取 | 子会话自动登录、剪贴板、浏览器已登录态 | 账号被滥用 | 不在模型上下文放密码；子会话不自动填凭据；敏感站点监控；短时 grant |
| 屏幕隐私 | 截图上传模型 | 机密/个人信息外泄 | 默认不存原图；上传前打码/裁剪；本地模型选项；用户同意 |
| 隐藏会话滥用 | 隐藏桌面/子会话 | 被 EDR 判定为 HVNC；用户不知情 | 明确 UI 指示；签名；可接管；不做隐身；合规评审 |
| 越权/提权 | UAC、管理员窗口、服务 | 系统被改 | 默认拒绝 UAC/安全设置；不以 SYSTEM 跑 Agent；UIPI 认知 |
| 审计被篡改 | 本地 JSONL | 无法追责 | hash-chain；中心审计；只追加；权限隔离 |
| 供应链 | crates/npm/pip/模型权重 | 后门 | 锁版本；SBOM；许可证扫描；签名校验 |
| 网络攻击 | 回环 HTTP/MCP | DNS rebinding/本地劫持 | Host/Origin 校验；Bearer；只绑 loopback；rmcp >=1.4.0 |

### 8.2 必须遵守的硬边界

1. **模型输出不可信**：所有动作先过策略引擎，再执行；模型不能改策略/审批结果。
2. **默认拒绝**：UAC、凭据、支付、验证码、ToS、安装/卸载、删除、注册表、防火墙、BitLocker、账户/安全设置、远程桌面配置。
3. **最小权限**：Agent 以标准用户运行；不以 SYSTEM 执行 computer use；需要服务时用命名管道 + ACL，不暴露宽泛 RPC。
4. **任务级时限/范围**：每个任务有 grant（应用/域名/路径/步数/时长/风险上限）；到期自动停止。
5. **可观察/可接管**：被控端托盘显示“AI 正在后台操作”；用户可一键暂停/接管/终止；不做隐身。
6. **审计闭环**：每次观察/动作/审批/结果都有事件；本地 + 中心；截图不落盘（默认）。
7. **隔离分级**：不可信任务用独立标准账户/VM；同用户子会话不是沙箱。
8. **数据最小化**：只截必要区域；敏感字段打码；不把 API Key/密码/Token 送入模型；外发 allowlist。
9. **MCP 安全**：本地默认；远程必须 OAuth 2.1；禁止 token 透传；工具签名/pin；速率限制；CVE 修复。
10. **合规**：许可证、Windows 许可、隐私/员工监控法规、专利 FTO 评审后再商用。

### 8.3 风险登记表

| 风险 | 概率 | 影响 | 等级 | 应对 |
|---|---|---|---|---|
| Prompt injection 导致越权 | 高 | 高 | **红** | 策略外置、审批、allowlist、红队、默认拒绝 |
| Home 版无 Child Session | 高 | 中 | 橙 | 隐藏桌面/窗口后台兜底；明确能力矩阵 |
| 子会话被 EDR/AV 误判 | 中 | 高 | 橙 | 签名、白名单沟通、透明 UI、企业预审 |
| 应用兼容性不足（Electron/游戏/DRM） | 高 | 中 | 橙 | 分级降级；不承诺全场景；人工兜底 |
| 剪贴板/凭据泄露 | 中 | 高 | 橙 | 剪贴板隔离/恢复；不打码不外发；敏感站点监控 |
| 审计缺失/被篡改 | 中 | 高 | 橙 | hash-chain + 中心审计 + 权限隔离 |
| MCP 供应链/协议漏洞 | 中 | 高 | 橙 | rmcp >=1.4.0；pin；扫描；最小暴露 |
| 许可证污染（AGPL/GPL） | 中 | 高 | 橙 | 只选 MIT/Apache；法务复核；隔离侧车 |
| 专利/FTO | 低–中 | 高 | 黄 | 早期 FTO；避免营销“隐身”；记录 prior art |
| 性能/成本超预期 | 中 | 中 | 黄 | 按需截图、缓存、批处理、预算 |
| 多 Agent 并发冲突 | 中 | 中 | 黄 | 单 seat 串行锁；租约；排队 |

### 8.4 合规、许可与专利

- **开源许可**：优先 MIT/Apache-2.0；避免 AGPL（Skyvern、旧 OmniParser YOLO 权重、Cua perception 扩展）与 GPL（AutoHotkey）进入闭源分发；侧车/可选组件也要评估“网络服务”触发 AGPL 的可能。
- **Windows 许可**：Child Session/RDP 主机能力与客户端版限制需实测并咨询法务；不要用未公开/不支持的多会话 hack。
- **专利**：微软 Agent Workspace/Child Session、HVNC 领域已有大量 prior art；实现前做 FTO，避免把“对用户隐藏”“绕过安全桌面”“凭据窃取”作为卖点；本报告不是法律意见。
- **隐私**：屏幕截图可能含个人信息/商业秘密；需用户明确同意、最小化、保留期、跨境传输评估；员工监控场景需符合当地劳动法。
- **安全合规**：签名发布、SBOM、漏洞响应、EDR 协作、渗透测试；不要关闭安全软件。

---

## 9. 待验证清单

| # | 待验证项 | 验证方法 | 影响 |
|---|---|---|---|
| 1 | Windows 11 **Home** 是否支持 Child Session | Home VM 调 `WTSEnableChildSessions`/`WTSGetChildSessionId` + ActiveX 连接 | 决定 Home 是否有 L2 |
| 2 | 客户端版 Pro/Enterprise 的 Child Session 并发/许可 | 实测父会话 + 子会话并存；查 RDP 主机/策略/许可 | 决定 L2 可用性 |
| 3 | 子会话内 DXGI/GDI/WGC 采集与 GPU 应用 | 在 seat host 内跑 Edge/Office/游戏，测帧率/黑屏 | 决定兼容性 |
| 4 | 隐藏桌面下 DWM/GPU/UWP 画面 | `CreateDesktop` + GDI/PrintWindow/WGC 对比 | 决定 Home 兜底 |
| 5 | 非活动桌面 `SendInput` 是否可靠 | 隐藏桌面内点击/输入，检查目标窗口 | 决定隐藏桌面可行性 |
| 6 | UIA 后台动作覆盖率 | Chromium/Electron/Office/UWP/Java 各 10 个控件 | 决定 L1 成功率 |
| 7 | UIPI/管理员窗口/安全桌面 | 标准用户 vs 管理员目标；UAC 场景 | 决定边界与提示 |
| 8 | 剪贴板隔离/恢复 | 子会话/隐藏桌面/Default 三桌面剪贴板 | 防泄露 |
| 9 | 多显示器/DPI/输入法 | 100/150/200%、竖屏、中文/emoji | 体验与成功率 |
| 10 | Agent Workspace 第三方 API | 关注 Microsoft 文档/Insider 计划 | L3 路线 |
| 11 | Headless Session API 稳定性 | 关注 `EXPERIMENTAL_WTSCreateHeadlessSession` 文档/行为 | 未来替代 L2 |
| 12 | Skydive 官方技术细节 | 等 OpenAI 官方页面/文档 | 仅影响借鉴，不影响落地 |
| 13 | Cua Driver 许可证/可嵌入性 | 核对 LICENSE、crate/二进制分发条款 | 选型 |
| 14 | Anode 机制独立复现 | 按其文档复现 Child Session；不依赖其代码 | 方案可信度 |
| 15 | 专利 FTO | 法务/专利检索（Child Session、Agent Workspace、HVNC） | 商用准入 |

---

## 10. 来源

> 访问日期均为 2026-12-16。证据等级见文首说明。

### 10.1 OpenAI Skydive

- [S1] TechCrunch, “OpenAI’s Skydive offers high-speed voice-controlled computer use”, 2026-12-14. <https://techcrunch.com/2026/12/14/openais-skydive-offers-high-speed-voice-controlled-computer-use/>（B）
- [S2] SiliconANGLE, “OpenAI launches Skydive, a faster real-time way for ChatGPT to operate a Mac”, 2026-12-14. <https://siliconangle.com/2026/12/14/openai-launches-skydive-a-faster-real-time-way-for-chatgpt-to-operate-a-mac/>（B）
- [S3] OpenAI 官网站内检索 `site:openai.com Skydive` 未返回结果（截至 2026-12-16）；官方一手材料待补。（C/待验证）

### 10.2 Computer use / Agent

- [S4] Microsoft Learn, “Computer Use in Azure OpenAI (classic)”, 2026. <https://learn.microsoft.com/en-nz/azure/foundry-classic/openai/how-to/computer-use?view=foundry-classic>（A）
- [S5] Anthropic, “Computer use tool” (`computer_toolset_20260801`). <https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool>（A）
- [S19] Windows Experience Blog, “Securing AI agents on Windows”, 2025-10-16. <https://blogs.windows.com/windowsexperience/2025/10/16/securing-ai-agents-on-windows/>（A）
- [S20] Microsoft Support, “实验性代理功能 / Agent workspace”, 更新至 2025-12-05. <https://support.microsoft.com/zh-cn/windows/ai/ai-features/experimental-agentic-features>（A）

### 10.3 MCP

- [S6] MCP Blog, “The 2026-07-28 Specification”, 2026-07-28. <https://blog.modelcontextprotocol.io/posts/2026-07-28/>（A）
- [S7] MCP Docs, “Versioning”. <https://modelcontextprotocol.io/docs/draft/learn/versioning>（A）
- [S8] MCP Spec, “Security Best Practices”. <https://modelcontextprotocol.io/specification/draft/basic/security_best_practices>（A）
- [S9] OWASP, “MCP Security Cheat Sheet”. <https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html>（A/B）
- [S10] crates.io `rmcp` 3.15.0 / GitHub `modelcontextprotocol/rust-sdk`. <https://crates.io/crates/rmcp/3.15.0>、<https://github.com/modelcontextprotocol/rust-sdk>（A）
- [S11] NVD, CVE-2026-42559（rmcp Streamable HTTP Host 头校验）. <https://nvd.nist.gov/vuln/detail/cve-2026-42559>（A）

### 10.4 Windows 桌面/会话

- [S12] Microsoft Learn, “Desktops”. <https://learn.microsoft.com/en-us/windows/win32/winstation/desktops>（A）
- [S13] Microsoft Learn, “SendInput function”. <https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput>（A）
- [S14] Microsoft Learn, “Child Sessions”. <https://learn.microsoft.com/en-au/windows/win32/termserv/child-sessions>（A）
- [S15] Microsoft Learn, “WTSEnableChildSessions”. <https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsenablechildsessions>（A）
- [S16] Microsoft Learn, “WTSGetChildSessionId”. <https://learn.microsoft.com/zh-cn/windows/win32/api/wtsapi32/nf-wtsapi32-wtsgetchildsessionid>（A）
- [S17] Microsoft Learn, “IMsRdpExtendedSettings::Property（ConnectToChildSession）”. <https://learn.microsoft.com/fil-ph/Windows/win32/termserv/imsrdpextendedsettings-property>（A）
- [S18] Microsoft Learn, “EXPERIMENTAL_WTSCreateHeadlessSession” 及 `EXPERIMENTAL_HEADLESS_SESSION_PARAMS`. <https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-experimental_wtscreateheadlesssession>（A，prerelease）
- [S30] Microsoft Learn, “PrintWindow function”. <https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-printwindow>（A）
- [S31] Microsoft Learn, “ADMX_TerminalServer policy（单 RDP 会话限制）”. <https://learn.microsoft.com/en-us/windows/client-management/mdm/policy-csp-admx-terminalserver>（A）

### 10.5 开源组件

- [S21] Anode README / GitHub. <https://github.com/skulitom/Anode>（B）
- [S22] Cua Driver 文档 “How Cua Driver works”、Windows 博客、仓库. <https://cua.ai/docs/cua-driver/concepts/how-cua-driver-works>、<https://cua.ai/blog/inside-windows-computer-use>、<https://github.com/trycua/cua>（B）
- [S23] Windows-MCP GitHub. <https://github.com/CursorTouch/Windows-MCP>（B，MIT）
- [S24] UI-TARS Desktop GitHub / 官方许可页. <https://github.com/bytedance/UI-TARS-desktop>、<https://seed-tars.com/1/>（B，Apache-2.0）
- [S25] Microsoft OmniParser GitHub（2026/7 权重 MIT；旧 YOLO AGPL）. <https://github.com/microsoft/OmniParser>（B）
- [S26] Agent-S GitHub. <https://github.com/simular-ai/Agent-S>（B，Apache-2.0，需以 LICENSE 复核）
- [S27] Skyvern Developers（AGPL-3.0）. <https://www.skyvern.com/developers>（B）
- [S28] Bytebot 官网（Apache-2.0）. <https://www.bytebot.ai/>（B）
- [S29] lowlevel-computer-use-mcp 官网/仓库. <https://codingmachineedge.github.io/lowlevel-computer-use-mcp/>（B/C，MIT README，早期）

### 10.6 本项目代码

- [S32] [server/src/main.rs](file:///workspace/rebleach-core-namb31jq/server/src/main.rs)（grants/audit）
- [S33] [client/src/protocol.rs](file:///workspace/rebleach-core-namb31jq/client/src/protocol.rs)（`ControlMsg`）
- 另见：[ai/mod.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/mod.rs)、[ai/tools.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/tools.rs)、[ai/model.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/model.rs)、[ai/vision.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/vision.rs)、[ai/bridge.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/ai/bridge.rs)、[client/src/desktop.rs](file:///workspace/rebleach-core-namb31jq/client/src/desktop.rs)、[client/src/capture/windows.rs](file:///workspace/rebleach-core-namb31jq/client/src/capture/windows.rs)、[service.rs](file:///workspace/rebleach-core-namb31jq/app/src-tauri/src/service.rs)

---

## 附录 A：术语

| 术语 | 含义 |
|---|---|
| MCP | Model Context Protocol，模型与工具/资源之间的开放协议 |
| MRTR | Multi Round-Trip Request，MCP 2026-07-28 的多轮请求机制，用于审批/补充参数 |
| CUA | Computer-Using Agent，能看屏幕并操作键鼠的智能体 |
| UIA | Windows UI Automation，可访问性/控件树 API |
| DDA | DXGI Desktop Duplication API，桌面复制采集 |
| WGC | Windows Graphics Capture |
| Child Session | 绑定到现有用户会话的环回远程桌面会话（Windows 官方） |
| Hidden Desktop | 通过 `CreateDesktop` 创建的不可见桌面（同会话） |
| Seat | 本报告中对“智能体专属后台会话/桌面”的称呼 |
| HVNC | Hidden Virtual Network Computing，隐藏桌面远程控制（双用途，需合规） |

## 附录 B：建议的工具面（概念）

| 工具 | 作用 | 默认风险 |
|---|---|---|
| `rb_status` | 设备/会话/显示器状态 | read |
| `rb_list_windows` | 窗口列表/进程/标题/DPI | read |
| `rb_observe` | 目标窗口 UIA 树 + 截图 + capture_id | read |
| `rb_act` | 元素/坐标/按键/滚动/输入（目标：window/seat/foreground） | normal/high |
| `rb_seat_start/stop/status` | 创建/销毁/查询后台 seat | normal |
| `rb_task_start/status/cancel` | 长任务 | normal |
| `rb_clipboard_get/set` | 作用域剪贴板 | normal/high |
| `rb_exec` | 命令执行 | **high/forbidden 默认** |
| `rb_approve` | 审批（或 MRTR） | 控制面 |
| `rb_done` | 结束并报告已验证/未验证 | read |

---

### 最后提醒

本报告的核心不是“选一个开源项目接进来”，而是**把“不占前台”拆成可验收的隔离级别**，并把**审批、授权、审计、急停**做成模型之外的系统能力。Skydive 证明了低延迟 computer use 的产品形态，但没有给出可复用组件；Rebleach 的机会在于：**用 Windows 官方 Child Session + 窗口级后台 + 现有 WebRTC/服务端 grant 体系，做出比通用 CUA 更可控、更可审计的远程智能体执行面。**
