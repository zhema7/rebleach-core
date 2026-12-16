# Rebleach `client/` 核心库与协议层：性能与功能优化评估

- 评估对象：`client/`（14.1k 行，含 `protocol / session / media / frame_assembler / video / term / tunnel / sshd / control / headless / cli`）
- 版本：workspace 0.4.2（edition 2024）
- 评估方式：**只读静态审查**（逐模块读源码 + 跨端协议比对 + 调用方核查），**未修改任何仓库文件**
- 编译验证状态：本沙箱内没有 Rust 工具链（`cargo` / `rustup` 均不存在，`/usr/local/cargo`、`~/.cargo`、`/opt` 下均无），`cargo check -p rebleach-client --no-default-features` **无法执行**。报告中的性能数字均标注为「代码事实」或「静态推演（待埋点确认）」两类，不含任何实测数据。

---

## 0. 结论摘要

`client/` 的传输分层（ctrl / input / media / audio / term / tunnel 六通道）与应用层 AIMD、帧分片、背压设计在同类自研远控里属于**偏上游水平**：不可靠无序媒体通道、1100B 防 IP 分片、按时间折算的背压水位、负载自适应降档、自愈看门狗都是正确的方向。当前问题不在"没有设计"，而在**三处测量缺失 + 五处确定性缺陷 + 两个架构级单点**。

**必须先修的确定性问题（P0，均为代码事实，非推测）**

| # | 问题 | 位置 | 影响 |
|---|---|---|---|
| 1 | 收到重复 `Incoming` 时直接覆盖 `session`，旧会话未 `teardown` | [session.rs:1003](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1003-L1006) | PeerConnection 与 5 个后台任务泄漏；重复信令下会累积僵尸会话 |
| 2 | `FrameAssembler` 对 3 字节全零消息越界索引 `data[3]` → panic | [frame_assembler.rs:50](file:///workspace/rebleach-core-vc9y11rn/client/src/frame_assembler.rs#L48-L54) | 对端（或中间人）发 1 条 3 字节消息即可打挂主控端收帧回调 |
| 3 | 每条消息 `spawn` 一个发送任务，不保证顺序 | [tunnel.rs:143](file:///workspace/rebleach-core-vc9y11rn/client/src/tunnel.rs#L143-L150)、[term.rs:413](file:///workspace/rebleach-core-vc9y11rn/client/src/term.rs#L413-L422) | 隧道字节流可能乱序 → 协议破坏；大输出下任务风暴 |
| 4 | 文件传输 48KB 原始块 base64 成 ~64KB JSON，走可靠有序 ctrl 通道 | [app.js:1217](file:///workspace/rebleach-core-vc9y11rn/app/ui/app.js#L1217)、[app.js:1233](file:///workspace/rebleach-core-vc9y11rn/app/ui/app.js#L1233-L1246) | 33% 带宽膨胀 + 队头阻塞 `Ping`/`MediaFeedback` → 码率误判 |
| 5 | 主控端无自动重连、无 ICE restart | [controller.rs:683](file:///workspace/rebleach-core-vc9y11rn/app/src-tauri/src/controller.rs#L683-L692) | 一次信令抖动/切网即整段会话结束，用户需手动重连（被控端有退避重连，主控端没有） |

**最大的延迟与弱网杠杆（P1/P2）**

- `relay_acceptance_min_wait = 8s`（[session.rs:270](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L268-L306)）：中继路径建连**平白多等 8 秒**，且无自适应。
- 默认 STUN 列表是 Google 官方节点（[session.rs:70](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L70-L74)），与紧邻注释"自建（香港，3 端口）+ 小米"**完全不符**；国内网络下不可达会让 gather 拖到超时。
- 关键帧在高码率下被切成几十片，**1% 丢包即可让关键帧失败率超过 25%**（静态推演），而恢复手段只有 1 次/秒的 `RequestKeyframe` + 2s 周期 IDR，弱网体验因此断崖式下降。
- 无任何建连分阶段埋点，导致"先量化再优化"这条团队要求目前无法执行。

---

## 1. 现状梳理

### 1.1 模块地图与线程模型

```
UI / CLI 输入
   │ ControlMsg (JSON text)
   ▼
session.rs ──┬─ 信令 WS (tokio-tungstenite, TLS pin 内置 CA)
             ├─ ctrl  DC "screen"  ordered+reliable   ← 控制面/Ping/反馈/剪贴板/文件
             ├─ input DC "input"   ordered+retrans3   ← 键鼠
             ├─ media DC "media"   unordered+retrans0 ← H.264 分片
             ├─ audio DC "audio"   ordered+retrans0   ← 16kHz PCM
             ├─ term  DC "term"    ordered+reliable   ← ConPTY 多路复用
             └─ tunnel DC "tunnel" ordered+reliable   ← TCP 多路复用
   ▼
video.rs（被控端）：WGC/DDA/GDI 采集 → GPU 下采样 → BGRA 回读 9.2MB
   → bgra_to_i420（scope 多线程）→ openh264 编码（单线程）→ mpsc(8)
   → send_loop（AIMD + 令牌桶 pacing + 丢最旧）→ media::fragment_frame
```

线程构成（被控端一次会话）：
- tokio worker（默认 = CPU 核数）
- 采集线程（`ABOVE_NORMAL`）、编码线程（`ABOVE_NORMAL`）、3 条转换 band 线程/帧（`BELOW_NORMAL`）
- WGC FrameArrived 回调线程（free-threaded，做 GPU 转换 + 回读）
- 输入注入线程（`rebleach-input`，独占，锁屏重建）
- 看门狗线程（500ms 轮询）

> 事实依据：[video.rs:333-465](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L333-L465)、[video.rs:469-760](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L469-L760)、[video.rs:1125-1166](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L1125-L1166)、[windows.rs:448-475](file:///workspace/rebleach-core-vc9y11rn/client/src/capture/windows.rs#L448-L475)。

### 1.2 信令协议 `protocol.rs`：结构正确，但缺版本协商与"单一事实源"

`WsMsg`（[protocol.rs:9-81](file:///workspace/rebleach-core-vc9y11rn/client/src/protocol.rs#L9-L81)）13 个变体 + `ControlMsg`（[protocol.rs:160-328](file:///workspace/rebleach-core-vc9y11rn/client/src/protocol.rs#L160-L328)）40 个变体，全部 `#[serde(tag=...)]` 无 `deny_unknown_fields`，因此：

- **加字段是双向安全的**（未知字段被忽略），这已被 `DeviceInfo`、`ControlMsg::SetQuality.max_width`、`MonitorDesc.is_virtual/origin_*` 的 `#[serde(default)]` 实践验证，并有单测覆盖（[protocol.rs:402-449](file:///workspace/rebleach-core-vc9y11rn/client/src/protocol.rs#L402-L449)、[protocol.rs:603-624](file:///workspace/rebleach-core-vc9y11rn/client/src/protocol.rs#L603-L624)）。
- **`ControlMsg::from_json` 是全量失败语义**：任何一个必填字段缺失/类型不符 → 整条消息 `None` → 静默丢弃（[protocol.rs:361-363](file:///workspace/rebleach-core-vc9y11rn/client/src/protocol.rs#L361-L363)）。这意味着"部分解析成功"不可能，新增必填字段会**静默吞掉该消息**而不是报错。
- 版本协商只用了 `Hello { proto, caps }`，且 `proto` 固定写死 2（[session.rs:1454-1459](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1454-L1459)），没有服务端能力通告。

**双副本一致性核查（逐字段比对结果）**

副本 A：[client/src/protocol.rs](file:///workspace/rebleach-core-vc9y11rn/client/src/protocol.rs#L9-L81)
副本 B：[server/src/main.rs](file:///workspace/rebleach-core-vc9y11rn/server/src/main.rs#L66-L144)

| 项 | 客户端 | 服务端 | 判定 |
|---|---|---|---|
| `Register` | id/role/pubkey/hostname/info | 同 | 一致 |
| `Connect` | `target` + **`auth: Option<String>`** | 仅 `target` | **有差异（有意）**：`auth` 只被局域网迷你信令消费（[lan.rs:199-207](file:///workspace/rebleach-core-vc9y11rn/app/src-tauri/src/lan.rs#L199-L207)），主服务端靠 serde 忽略未知字段自然丢弃 |
| `Turn` / `Incoming` / `Sdp` / `Ice` / `SessionEnd` / `Keepalive` / `Heartbeat` / `Evict` / `Error` / `Emergency` / `EmergencyAck` | — | — | 字段与 tag 完全一致 |
| `DeviceInfo` | 8 字段 + `PartialEq` | 8 字段 | 字段一致，仅 derive 不同 |
| `Role` | `role_from_str()` | `from_str_lossy()` + `Display` | 行为等价，实现不同 |
| `ControlMsg` | 客户端唯一一份 | 不参与 | **服务端只做不透明转发**，因此 `ControlMsg` 演进无跨端同步成本 |

结论：**当前只有一处真实差异（`Connect.auth`），且是设计使然**。但两边都没有任何机制阻止未来漂移。

一处需要补的约束：旧服务端收到**未知 `type`** 时不是静默忽略，而是回 `Error{code:"bad_json"}`（[main.rs:593-599](file:///workspace/rebleach-core-vc9y11rn/server/src/main.rs#L593-L599)）。所以新增 `WsMsg` 变体的灰度策略必须是"服务端先上线"。

### 1.3 会话层 `session.rs`：分层合理，关键路径上有两处"时代遗留"

已做对的部分（无需改动）：
- 三类通道的可靠性语义与用途匹配（媒体 `max_retransmits=0`、输入 `=3`、控制/终端/隧道 reliable）。
- trickle ICE，SDP 只带 ufrag（[session.rs:2259-2286](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L2259-L2286)）。
- 虚拟网卡与 CGNAT 排除（[session.rs:275-304](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L275-L304)）——这条对"避免走 Tailscale DERP 假直连"非常关键。
- 会话收尾非阻塞（`teardown` 先 abort 任务再把 `pc.close()` 丢后台，[session.rs:608-626](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L608-L626)）。

需要处理的部分：
1. **`Incoming` 覆盖泄漏**（见 P0-1）。
2. **音频播放初始化在建连关键路径上**：`AudioPlayback::start()`（cpal 设备枚举 + WASAPI 流建立）在 `create_offer` 之前同步执行（[session.rs:1223-1244](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1223-L1244)，对比 [session.rs:1487](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1487-L1500)）。cpal 首次初始化在 Windows 上通常是数十到数百毫秒，**直接加在 SDP 发往对端之前**。
3. **旧协议回退判据是"通道是否被通告"而不是"是否打开"**：`media_seen` 在 `on_data_channel` 时就置真（[session.rs:2114](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L2110-L2139)），而回退定时器读的也是这个标志（[session.rs:1908-1926](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1906-L1927)）。若 media 通道被通告但 `on_open` 迟迟不到，被控端会**既不回退也不启动采集**（画面永久黑屏）。这是一条低概率但难排查的死锁路径。
4. **每 250ms 一次的桌面状态探测**（[session.rs:159-197](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L159-L197)）与 `recv_timeout` 内的 `is_secure_desktop()`（[windows.rs:584-596](file:///workspace/rebleach-core-vc9y11rn/client/src/capture/windows.rs#L584-L596)）会持续调 `OpenInputDesktop`。

### 1.4 帧装配 `media.rs` + `frame_assembler.rs`：设计正确，实现有两处可省一次拷贝

事实：
- M1 帧头 18B（MAGIC/VERSION/flags/frame_seq/frag_idx/frag_cnt/capture_ts/w/h），分片 1100B（[media.rs:12-19](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L12-L19)），只维护"当前一帧"，新 `frame_seq` 到达即丢旧帧（[media.rs:145-157](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L145-L157)），超时 200/500ms、关键帧请求 1 次/秒限流（[media.rs:24-28](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L24-L28)、[media.rs:197-225](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L197-L225)）。序号回绕安全比较也做了（[media.rs:247-249](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L247-L249)）。

三格式共存（M1 帧头 / 旧 8B 头 / 纯 Annex-B）历史包袱清晰，但 `FrameAssembler` 承担了格式嗅探，其中：
- 越界 panic（P0-2）；
- 每个分片 `msg[HDR_LEN..].to_vec()`，收齐后再整帧拼一次（[media.rs:159-176](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L159-L176)）→ 每帧 2 次全量拷贝。100KB 关键帧 @ 2s 周期，代价不大；8Mbps 高码率下会到 ~20MB/s 的无谓拷贝与同量分配。
- `frags: Vec<Option<Vec<u8>>>` 每帧 `resize_with` 重建，导致每帧一次 `frag_cnt` 长度的分配表。

### 1.5 终端 / SSH / 隧道：能力完整，写出路径有顺序风险

| 通道 | 关键路径 | 事实 |
|---|---|---|
| term | ConPTY 派生（`CreateProcessAsUserW` + `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`）→ 输出回调 → `split_text(4096)` → DC | 输出异常字节有流式 UTF-8 清洗（[term.rs:189-236](file:///workspace/rebleach-core-vc9y11rn/client/src/term.rs#L189-L236)），语义正确 |
| sshd | russh 仅监听 `127.0.0.1:<随机>`，tunnel 的 `ssh` 目标 connect 到它 → TCP 泵复用 | 复用干净，无二次实现（[sshd.rs:1-16](file:///workspace/rebleach-core-vc9y11rn/client/src/sshd.rs#L1-L16)） |
| tunnel | `resolve_target` 只允许回环/私网（拒绝域名与公网） | 防跳板设计正确（[tunnel.rs:253-269](file:///workspace/rebleach-core-vc9y11rn/client/src/tunnel.rs#L253-L269)） |
| 三者共性缺陷 | `send()` 每条消息 `rt.spawn` 一个任务 | 顺序不保证 + 单条 `read` 8KB 就 spawn 一次，`dir /s` 或 `bcp` 级别输出会产生大量短命任务 |

另外 tunnel 写侧 `mpsc::channel(64)` 有一定缓冲，读侧 8192B 缓冲切 16KB 分片（[tunnel.rs:205-242](file:///workspace/rebleach-core-vc9y11rn/client/src/tunnel.rs#L205-L242)），实际每包只有 ~8KB，分片逻辑空转。

### 1.6 CLI 无界面链路 `headless.rs`

`connect()`（[headless.rs:102-474](file:///workspace/rebleach-core-vc9y11rn/client/src/headless.rs#L102-L474)）只建 `term`/`tunnel` 两条 DC，不触发被控端采集 —— 这个设计让 `exec/tunnel/proxy` 在被控端近乎零开销，是本仓库最值得保留的架构决策之一。

缺口：链路建立后**没有任何 RTT/质量监控**，也没有 `Ping/Pong`；`exec` 的超时是 500ms 轮询 + 整体 deadline（[cli.rs:117-151](file:///workspace/rebleach-core-vc9y11rn/client/src/cli.rs#L117-L151)），无法区分"命令慢"和"链路坏"。

---

## 2. 性能评估

### 2.1 连接建立时延（分阶段，含可疑项）

| # | 阶段 | 代码依据 | 估算 / 性质 |
|---|---|---|---|
| 1 | DNS + TCP + TLS1.3 握手 | [tls.rs:12-23](file:///workspace/rebleach-core-vc9y11rn/client/src/tls.rs#L12-L23) | 1–2 RTT。**每次调用都新建 `ClientConfig`**（含 PEM 解析），rustls 会话票据缓存随之丢失 → 无法 TLS 恢复，重连仍是全握手 |
| 2 | `Register` → `Connect` → 服务端 grant 校验（SQLite） → `Incoming` | [main.rs:729-785](file:///workspace/rebleach-core-vc9y11rn/server/src/main.rs#L729-L785) | ≤1 RTT + 1 次 DB 事务 |
| 3 | 建 PC + 5 条 DC + **cpal 初始化** | [session.rs:1142-1162](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1142-L1162)、[session.rs:1225](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1225) | 20–300ms，主要不确定项是 cpal |
| 4 | `create_offer` + `set_local_description` | [session.rs:1487-1500](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1487-L1500) | **待确认**：若 webrtc-rs 0.11 的 `set_local_description` 内部等待 Gather 完成，则 SDP 实际要等 STUN 收集结束才发出（最坏 5s），与文件头注释"trickle 化之后 SDP 立即发出"矛盾。这是第一优先要埋点确认的点 |
| 5 | SDP 传输 + `Answer` + 双端 ed25519 验签 + 2 次 TOFU 文件读 | [session.rs:1014-1042](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1014-L1042)、[identity.rs:122-141](file:///workspace/rebleach-core-vc9y11rn/client/src/identity.rs#L122-L141) | 1–2 RTT；每次 `tofu_check` / `pinned_pubkey` 都完整读+可能写一遍 `known_peers.json`（阻塞 IO 在 async 上下文中） |
| 6 | ICE connectivity check | [session.rs:268-306](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L268-L306) | 0.5–2 RTT |
| 7 | **接受 relay 候选的强制等待** | `set_relay_acceptance_min_wait(8s)` | 中继路径 **+8s**（确定性） |
| 8 | DTLS 握手 + SCTP INIT + DCEP | — | 1.5–2 RTT |
| 9 | 被控端采集启动 → 首帧 | [video.rs:376](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L376)（700ms GDI 首帧兜底） | 0–700ms（WGC 静止桌面不出帧时走 GDI 兜底） |

**综合静态推演**：直连典型 0.6–1.5s；走 TURN 的中继路径 8.5–10s；若默认 STUN（Google）不可达，再叠加最多一个 gather 超时窗口。

`DEFAULT_STUN_LIST` 的注释写明"自建（香港，3 端口）+ 小米"，实际代码是 `stun.l.google.com` / `stun1.l.google.com` / `stun.miwifi.com`（[session.rs:61-74](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L61-L74)）。**注释与代码不一致，且在国内网络环境下前两个节点通常不可达**，属于确定性浪费。

### 2.2 端到端延迟预算

**视频（被控端 → 主控端出图）**

| 环节 | 估算 | 备注 |
|---|---|---|
| WGC 回调内 GPU 缩放 + `Map` + 9.2MB memcpy | 5–15ms | 1920×1200 BGRA |
| `bgra_to_i420`（3 条 band 线程，每帧新建） | 2–6ms | 含每帧 3–4 次 `SetThreadPriority` |
| openh264 编码（1080p，CameraVideoRealTime） | 10–17ms | 源码注释实测 10ms / 29ms（ScreenContent） |
| `mpsc(8)` + `queue(2)` 排队 | 0–33ms | 抖动主因 |
| 令牌桶 pacing | ≤1 帧时间 | 见 2.3 |
| 网络单程 | RTT/2 | — |
| 重组 + 解码 + 渲染 | 5–20ms | 主控端 WebCodecs 硬解 |
| **合计** | **约 60–120ms** | 软件链路贡献 30–50ms，是"感知延迟"里唯一可被我们压缩的部分 |

**输入（主控端 → 被控端生效）**

| 环节 | 估算 | 备注 |
|---|---|---|
| 合并 tick | 0–16ms（均值 8ms） | [session.rs:920-947](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L920-L947) |
| input DC 传输 | RTT/2 | ordered + `max_retransmits=3` |
| 注入线程队列 + `attach_for_injection` | 0.1–1ms | 每条消息都 `OpenInputDesktop`/`SetThreadDesktop` |
| enigo `SendInput` | <0.5ms | — |
| **合计** | **约 30–80ms**（含 RTT） | 本地可控项只有那 8ms 均值 |

### 2.3 吞吐与码率自适应

**协议开销（静态计算，按 IPv4/UDP + DTLS1.2 AEAD + SCTP DATA）**

| 组成 | 字节/消息 |
|---|---|
| 应用帧头 | 18 |
| 负载 | ≤1100 |
| SCTP DATA chunk 头 | 16 |
| DTLS record（13 头 + 16 tag） | 29 |
| UDP + IPv4 | 28 |
| **线上总计** | **≈1191** |
| **相对负载开销** | **≈8.3%** |

把 `FRAG_BYTES` 从 1100 提到 1200 只能把开销从 8.3% 降到 7.6%（约 0.7 个百分点），收益远小于"减少每帧拷贝"和"关键帧 FEC"。**不建议为此改动分片尺寸**（还牵涉 IPv6 最小 MTU 1280 的边界）。

真正值得关注的是 **AIMD 与编码器的耦合方式**：

- 决策周期 500ms，反馈周期 200ms（[video.rs:1029-1062](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L1029-L1062)、[session.rs:1379-1424](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1379-L1424)）。
- 降码率 `×0.75`，升码率 `×1.15`；从 8Mbps 掉到 150kbps 约 7s，从 150kbps 回到 8Mbps 约 14s。参数本身合理。
- **但 openh264 0.8 不支持运行中改码率**，所以每次有效变更都走"**重建编码器 + 强制 IDR**"（[video.rs:569-591](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L569-L591)），并附加 2s（下行）/10s（上行）的最小重建间隔。后果：
  - 每次升降都伴随一次 IDR 峰值与帧间空洞；
  - 上行受 10s 门限压制，`stats.bitrate`（pacing 用）与实际编码输出码率**长时间不一致**；
  - 偏差 ≤8% 时直接把 `cur_bps` 同步成 `target`，但编码器实际没有改（[video.rs:592-593](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L592-L593)）——这会掩盖真实行为，让"码率"指标失去意义。

**pacing burst**：`burst = 200ms × rate`（[video.rs:903-917](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L903-L917)）。稳态帧小于 burst，影响不大；但对 100–300KB 的 IDR 会形成 100–200ms 的瞬时排队。结合 `queued_ms > 260ms` 的降码率阈值，高码率下的 IDR 峰值接近阈值边缘。

**背压**：水位按时间折算（250ms）确实比固定字节数正确（[video.rs:96-98](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L96-L98)、[video.rs:609-621](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L609-L621)），并且在编码前丢帧（避免切断参考链），这一点做得比多数自研实现好。

### 2.4 CPU / 内存占用

| 项 | 量级 | 性质 |
|---|---|---|
| WGC 回读缓冲池 | 3 × 9.2MB ≈ 27.6MB | 代码事实（1920×1200×4，`CreateFreeThreaded(...,2,...)` + 复用池 3） |
| I420 池 | 2 × 3.5MB ≈ 7MB | 代码事实 |
| 每帧内存带宽 | 回读 9.2MB + 转换读 9.2MB + 写 3.1MB ≈ 21.5MB/帧 → 30fps ≈ **645MB/s** | 静态推演 |
| 编码 CPU | 单核 30–50%（1080p @30fps） | 源码注释实测（10–17ms/帧） |
| 转换线程创建 | 每帧 `thread::scope` 建 3–4 条 OS 线程 ≈ 100–130 次/秒 | 代码事实（[video.rs:1146-1165](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L1146-L1165)），Windows 上每次数十 µs |
| 控制器接收无界队列 | `mpsc::unbounded_channel::<Vec<u8>>`（[session.rs:1253](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1253)） | 渲染/解码卡顿时无背压，**内存无上限增长** |
| 音频 | 16kHz mono i16 = **256kbps** 裸 PCM | 代码事实（[audio.rs:14-20](file:///workspace/rebleach-core-vc9y11rn/client/src/audio.rs#L14-L20)） |

被控端**多主控端并发**时还有一处明确错误：`USER_MAX_WIDTH` / `ACTIVE_MAX_WIDTH` 是进程级静态变量（[video.rs:176-202](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L176-L202)），任一主控端下发 `SetQuality` 会改到所有会话的编码宽度；`TERM_DC`、`TERM_AUDIT` 同样是全局单槽（[session.rs:730-738](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L730-L738)），第二路主控端接入会顶掉第一路的终端与审计。

### 2.5 弱网表现

**丢包放大（静态推演，分片级独立丢包）**

平均帧大小 = 总码率 / 8 / fps；帧丢包率 = `1-(1-p)^分片数`。

| 场景 | 平均帧 | 分片数 | p=1% 帧丢失 | p=3% 帧丢失 |
|---|---|---|---|---|
| 1080p @2Mbps/30fps | 8.3KB | 8 | 7.7% | 21.6% |
| 1080p @2Mbps/30fps 关键帧（≈4×均值） | 33KB | 30 | **26%** | **60%** |
| 1080p @8Mbps/30fps 关键帧 | 133KB | 121 | **70%** | ≈98% |
| 720p @600kbps/30fps | 2.5KB | 3 | 3.0% | 8.7% |

结论：**码率越高，关键帧越不可能完整到达**。而恢复路径只有：
1. `RequestKeyframe`（1 次/秒限流，[media.rs:213-225](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L213-L225)）；
2. 发送端 2s（<1Mbps 时 5s）周期 IDR（[video.rs:631-637](file:///workspace/rebleach-core-vc9y11rn/client/src/video.rs#L631-L637)）。

也就是说在高码率 + 1% 丢包下，主控端会出现"**每秒请求关键帧 → 关键帧又大概率残缺 → 继续请求**"的自激振荡，画面长时间停在旧帧。这是当前弱网体验最差的根因，且**不是参数问题，是缺 FEC/缺分层**的机制问题。

**其他弱网缺口**
- 无 ICE restart、无连通性探测重连（`pc` 一旦 Failed 就整个会话结束）。
- 无 jitter buffer / 无帧级时间戳抖动补偿（`capture_ts_ms` 已在帧头里，但没有被用于渲染调度，白带了 4 字节）。
- 音频无 Opus、无 PLC（丢包直接静音/爆音），256kbps 在弱网下反而放大拥塞。
- 无带宽探测（probe），AIMD 只能靠丢帧率试探，恢复慢且抖。

### 2.6 必须补的量化手段（否则后续优化无法验证）

当前**只有日志**，没有任何结构化指标。建议按下面的最小集合加埋点（成本低、不改协议）：

1. **建连阶段计时**：WS 连上 / Register 发出 / Incoming 收到 / offer 发出 / answer 收到 / ICE connected / DTLS done / DC open / 首帧到达，9 个时间戳一次打出（单条 `connect_metrics` 日志 + 可选 `SessionEvent`）。
2. **Gather 计时**：开始/结束/有效候选数，用来确认 2.1 中第 4 项到底是否阻塞 SDP。
3. **发送侧**：`queued_ms`、`fps_sent`、`skip_encoder`、`drop_queue`、`idr_interval_ms`、`enc_rebuild_count`。
4. **接收侧**：`frame_loss_pct`、`keyframe_req_count`、`reassembly_wait_ms`（P50/P95）、`end_to_end_ms`（用 `capture_ts_ms` − 本机时钟，需先做一次时钟偏移估计）。
5. **链路**：`kind`（lan/direct/relay）、`rtt_ms`、`goodput_kbps`、`sctp_buffered_ms`。

---

## 3. 功能可迭代点（对照同类产品）

| 能力 | 现状 | 同类基线（RustDesk / AnyDesk / Parsec / Sunshine+Moonlight） | 缺口优先级 |
|---|---|---|---|
| 视频编码 | openh264 软件编码，Baseline | 硬件编码（NVENC/QSV/AMF/VideoToolbox）+ H.265/AV1 | **高**（CPU 与画质双收益） |
| 弱网鲁棒 | 无 FEC、无分层 | FEC 或 SVC/可分层，或 RTP+NACK | **高** |
| 会话恢复 | 无（断即结束） | ICE restart + 会话保持 + 断线重连 | **高** |
| 系统声音 | 无（只有麦克风单向） | WASAPI loopback + Opus | **高**（"远程工作站"刚需） |
| 音频编码 | 裸 PCM 256kbps | Opus 24–64kbps + PLC | 中高 |
| 剪贴板 | 纯文本、无大小上限、走 ctrl 通道 | 文本/图片/文件列表 + 限长 | 中 |
| 文件传输 | base64 JSON 走可靠 ctrl 通道 | 独立通道 + 二进制 + 断点续传 + 校验 | 中高 |
| 输入 | 绝对坐标键鼠、单字符 KeyDown | 相对鼠标/FPS 模式、光标形状同步、IME/Unicode 直传、手柄 | 中 |
| 终端 | ConPTY + 多 sid + asciicast 审计 | 成熟（已达标） | — |
| 隧道/SSH | 内置 russh + 私网白名单 | 成熟（已达标） | — |
| 虚拟屏 | 支持增删 + 分辨率切换 | 成熟（已达标） | — |
| 可观测性 | 仅日志 | 指标导出 + 连接质量面板 | 中高 |
| AI / MCP | 无 | 参考 Skydive 类"一台主机远程驱动被控端 + computer use" | **高（团队主线 3）** |
| 授权模型 | TOFU + 会话级信任（终端/隧道同权） | 按能力分权（看屏/输入/终端/隧道分别授权） | 中高 |

**关于团队主线 3（AI/MCP/computer use）的现状判断**：地基其实已经齐了 —— `headless.rs` 提供了"不采集、近乎零开销"的控制链路，`term` 提供 exec，`tunnel` 提供任意私网 TCP，`capture` 提供单帧抓取（`Capture::first_frame` / `gdi_snapshot`），app 侧已启用 `Win32_UI_Accessibility`。缺的是**一层面向 agent 的薄适配**（截图快照 → JPEG/PNG、结构化 UI 树、动作序列），以及"快照模式不启完整编码管线"的开关。这条线成本不高、与现有分层兼容，优先级应排在编码器重构之前。

---

## 4. 优化建议清单（按收益/成本排序）

> 排序依据：`收益（体验/带宽/CPU）÷ 成本（人日 + 回归面）`，同时把"会碰 `protocol.rs` ↔ `main.rs` 双副本"的项单独标出风险。

### P0 — 确定性缺陷，先修（低风险、无需协议变更）

| # | 建议 | 位置 | 收益 | 成本 | 风险 |
|---|---|---|---|---|---|
| P0-1 | `Incoming` 重建前先 `teardown()` 旧会话 | [session.rs:1003](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1003-L1006) | 消除 PC/任务泄漏（重连稳定性） | 极小 | 低 |
| P0-2 | `FrameAssembler` 加 `data.len() >= 4` 保护 | [frame_assembler.rs:51](file:///workspace/rebleach-core-vc9y11rn/client/src/frame_assembler.rs#L50-L54) | 消除可被对端触发的 panic | 极小 | 低（纯防御） |
| P0-3 | term/tunnel/`push_driver_status` 改为"每通道一个写任务 + mpsc" | [term.rs:413](file:///workspace/rebleach-core-vc9y11rn/client/src/term.rs#L413-L422)、[tunnel.rs:143](file:///workspace/rebleach-core-vc9y11rn/client/src/tunnel.rs#L143-L150)、[session.rs:115](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L115-L118) | 恢复顺序保证 + 消除任务风暴 | 小 | 低（内部重构） |
| P0-4 | 文件传输迁到独立 `file` DC + 二进制分块（去掉 base64） | [session.rs:1142](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1142-L1162)、app.js | 带宽 −25%、控制面不再被队头阻塞 | 中 | **中**：需新增 DC label；旧被控端无该通道时回退 ctrl。需同时改 app 前端 |
| P0-5 | 主控端自动重连（信令断开 → 退避重连 + 重新 `Connect`） | [controller.rs:683](file:///workspace/rebleach-core-vc9y11rn/app/src-tauri/src/controller.rs#L683-L692) | 抖动不再等于"会话结束" | 中 | 低（不改协议） |

### P1 — 延迟，性价比最高的一组

| # | 建议 | 位置 | 收益 | 成本 | 风险 |
|---|---|---|---|---|---|
| P1-1 | 加建连分阶段埋点（2.6 的 9 个时间戳） | session.rs / headless.rs | 让后续所有优化可量化 | 小 | 低 |
| P1-2 | `relay_acceptance_min_wait` 自适应：首会话 8s；若上次会话走 relay 或本机无 host/srflx 候选 → 1–2s | [session.rs:270](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L268-L306) | 中继用户建连 −6~7s | 小 | 低（只影响建连策略） |
| P1-3 | `DEFAULT_STUN_LIST` 改回自建/可配置，并修正注释 | [session.rs:61-74](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L61-L74) | gather 从"最坏超时"回到"1 个 RTT" | 极小 | 低（默认值变更需发版说明） |
| P1-4 | cpal 初始化移出关键路径（`audio` DC `on_open` 里再做，或 spawn） | [session.rs:1223-1244](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1223-L1244) | 建连 −20~200ms | 小 | 低 |
| P1-5 | `tls::connector()` 缓存到 `OnceLock` | [tls.rs:12-23](file:///workspace/rebleach-core-vc9y11rn/client/src/tls.rs#L12-L23) | 重连省去 PEM 解析并恢复 TLS 会话票据 | 极小 | 低 |
| P1-6 | 输入合并 tick 16ms → 8ms（或队列空闲立即 flush） | [session.rs:924](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L920-L947) | 输入延迟 −8ms 均值 | 极小 | 低（包率 ×2，可忽略） |
| P1-7 | trickle 候选 50ms 合并成一批发出 | [session.rs:2277](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L2259-L2286) | 减少 WS 帧；服务端每条候选一次 SQLite grant 查询（[main.rs:829-845](file:///workspace/rebleach-core-vc9y11rn/server/src/main.rs#L829-L845)）→ 建连期 DB 争用下降 | 小 | 低（协议字段 `candidates: Vec<String>` 本就是数组） |
| P1-8 | TOFU 内存缓存 + 单次写入，避免每会话多次全文件读写 | [identity.rs:122-141](file:///workspace/rebleach-core-vc9y11rn/client/src/identity.rs#L122-L141) | 省 2–10ms 并消除 async 里的阻塞 IO 与并发写风险 | 小 | 低 |
| P1-9 | 旧协议回退判据由"通道已通告"改为"media 通道 N 毫秒内未 open" | [session.rs:1906-1927](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1906-L1927) | 消除"黑屏死锁"边界 | 小 | 低 |

### P2 — 吞吐与弱网（机制级，收益大但要回归）

| # | 建议 | 收益（预期） | 成本 | 风险 |
|---|---|---|---|---|
| P2-1 | **帧级 FEC**：每帧追加 1–2 个 XOR/RS 修复分片（仅关键帧，或按丢包率自适应开启） | 1% 丢包下关键帧成功率 26% → >95%，代价 +10–20% 带宽；这是弱网体验最大杠杆 | 中 | 中：需在 `media.rs` 帧头加 `fec_k` 字段 → **必须双端同步**（`client/src/protocol.rs` 与 `server/src/main.rs` 不涉及，但被控端/主控端版本必须对齐，靠 `Hello.caps` 门控） |
| P2-2 | 关键帧请求策略：由"丢一帧即请求"改为"持续丢包 + 指数退避" | 消除 1 次/秒的 IDR 自激振荡 | 小 | 低（纯接收侧策略） |
| P2-3 | 重组零拷贝：分片存 `Bytes` 切片，输出 `BytesMut` | 高码率下省 ~20MB/s 拷贝与同量分配 | 小 | 低 |
| P2-4 | `bgra_to_i420` 用常驻线程池替代每帧 `thread::scope` | 省 100+ 次/秒线程创建 + 每帧 3–4 次 `SetThreadPriority`，降低抖动 | 中 | 低 |
| P2-5 | AIMD 决策 500ms → 250ms；pacing `burst` 限 20ms 数据量 | 更快的拥塞响应 + 减少 IDR 峰值的排队 | 小 | 低（需重新标定阈值，避免振荡） |
| P2-6 | 编码器码率变更策略：改为"固定高码率编码器 + 发送侧丢弃/降质"，或明确 `cur_bps` 语义 | 消除每次自适应都重建编码器 + 强制 IDR 的代价 | 中 | 中（编码路径改动，需真机验证画质） |
| P2-7 | 控制器收帧通道改有界（丢最旧） | 渲染卡顿不再导致内存无上限增长 | 小 | 低 |
| P2-8 | 编码宽度/画质状态从进程级静态改为会话级 | 多主控端并发时互不干扰（当前是功能错误） | 中 | 中：牵动 `video.rs` 全局 `USER_MAX_WIDTH` 与 `TERM_DC` 单槽设计 |

### P3 — 功能迭代（按团队三条主线排序）

| # | 建议 | 对应主线 | 成本 | 风险 |
|---|---|---|---|---|
| P3-1 | 系统声音采集（WASAPI loopback）+ Opus 编解码 | 性能/功能 | 中 | 中（新增依赖，Android 端无法复用） |
| P3-2 | 硬件编码后端（Media Foundation / NVENC），保留 openh264 兜底 | 性能 | 大 | 中（Windows 专属，必须留在 `capture/`/`video.rs`，不得进平台中立层） |
| P3-3 | 会话恢复：ICE restart + 重连后复用会话 ID | 功能 | 中 | 中（需 `WsMsg` 新增字段/变体 → **服务端先上线**） |
| P3-4 | **MCP / computer-use 适配层**：截图快照（不启编码管线）、UI 树、动作序列、文件读写 | 主线 3 | 中 | 低（新增模块，不改现有协议；建议放 `client/src/agent_api.rs` 或独立 crate） |
| P3-5 | 剪贴板富类型 + 大小上限 + 独立通道 | 功能 | 小 | 低 |
| P3-6 | 能力分权：终端/隧道/文件各自授权（当前同会话同权） | 安全/功能 | 中 | 中（服务端 grant 模型改动） |
| P3-7 | 指标导出（Prometheus / 结构化日志） | 可观测 | 小 | 低 |

---

## 5. 协议兼容红线（双副本）与变更流程

### 5.1 变更分级（写进两边的文件头注释，作为评审 checklist）

| 变更类型 | 是否安全 | 理由 | 灰度方式 |
|---|---|---|---|
| 给 `ControlMsg` 加变体 | ✅ 安全 | 旧端 `from_json` 失败 → 整条忽略（[protocol.rs:361-363](file:///workspace/rebleach-core-vc9y11rn/client/src/protocol.rs#L361-L363)） | 直接发；建议在忽略分支加 `debug!` 便于排查 |
| 给 `ControlMsg` 现存变体加字段 | ✅ 安全 | 必须 `#[serde(default)]`，且默认值语义必须等于"旧行为" | 直接发 |
| 给 `ControlMsg` 删/改字段或语义 | ❌ 破坏性 | 旧端会静默丢弃整条消息 | 双端同步发版 + 用 `Hello.caps` 门控 |
| 给 `WsMsg` 加变体 | ⚠️ 需服务端先上线 | 旧服务端对未知 `type` 回 `Error{bad_json}`（[main.rs:593-599](file:///workspace/rebleach-core-vc9y11rn/server/src/main.rs#L593-L599)） | 服务端先发；客户端收到 `bad_json` 时降级 |
| 给 `WsMsg` 现存变体加字段（服务端不读） | ✅ 安全 | 服务端无 `deny_unknown_fields`（`Connect.auth` 即先例） | 直接发 |
| 给 `WsMsg` 加服务端需要读的字段 | ⚠️ 双端同步 | 服务端不读就等于没有 | 服务端先上线 |
| 改 `media.rs` 帧头（MAGIC/VERSION/字段） | ⚠️ 双端同步 | 有 `VERSION` 半字节可做门控（[media.rs:12-13](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L12-L13)、[media.rs:66-68](file:///workspace/rebleach-core-vc9y11rn/client/src/media.rs#L66-L68)） | 用 `Hello.caps` 协商新帧格式，`is_media_frame` 已按 VERSION 判别 |
| 改 `term`/`tunnel` 帧格式 | ⚠️ 双端同步 | 无版本字段，靠 `[type]` 判别 | 先加 `TYPE_HELLO` 能力帧，再切格式 |

### 5.2 降低漂移风险的三条低成本措施

1. **CI 守护**：在两个 crate 各加一个 `#[test]`，把 `WsMsg` 的 `type` 标签集与每个变体的字段名/可选性序列化成固定 JSON（golden），任一侧改动而另一侧未改时快照不一致即可发现。这比"靠人记"可靠，且不需要合并 crate。
2. **契约注释**：当前 [protocol.rs:1](file:///workspace/rebleach-core-vc9y11rn/client/src/protocol.rs#L1) 只写了"client 与 server 共用的定义副本"，建议补上"改动流程 + `Connect.auth` 为客户端专有字段"的说明，避免后人误删。
3. **能力门控优先于版本号**：所有新能力走 `Hello.caps`（字符串集合，天然向后兼容），而不是提高 `proto` 数字。当前 `proto` 被写死为 2（[session.rs:1454-1459](file:///workspace/rebleach-core-vc9y11rn/client/src/session.rs#L1454-L1459)），建议后续只加 caps、不再动 proto。

---

## 6. 验证方式与遗留风险

### 6.1 本次已做 / 未做

| 项 | 状态 |
|---|---|
| 逐模块静态审查（14.1k 行，含 6 个通道与全部装配/自适应逻辑） | ✅ |
| 双副本协议逐字段比对（`WsMsg` 13 变体 + `DeviceInfo` + `Role` + `SdpKind`） | ✅ 仅 `Connect.auth` 差异，属设计 |
| 跨端调用方核查（`app/src-tauri` 的 agent/controller/lan、`app/ui/app.js`） | ✅ |
| `cargo check -p rebleach-client --no-default-features` | ❌ **未执行**：沙箱无 Rust 工具链（`cargo`/`rustup` 缺失） |
| 单元测试执行 | ❌ 同上 |
| Windows 真机（WGC/cpal/注入/ConPTY） | ❌ 需 Windows 集成工程师 |

建议在有工具链的环境执行（不改代码，仅验证）：

```bash
cargo check -p rebleach-client --no-default-features
cargo test  -p rebleach-client --no-default-features
cargo test  -p rebleach-client            # Windows 上覆盖 video/term/tunnel
```

注：`--no-default-features` 下 `video/control/capture/audio/term(host)/tunnel(host)/sshd_impl` 全部被 cfg 掉，平台中立层（`protocol/media/frame_assembler/identity/tls/headless/cli`）可编译，但**恰好避开了 P0-2 所在文件的桌面分支与 P0-3 的 host 实现**——所以这个命令只能验证"平台中立层没坏"，不能替代对 P0 项的验证。

### 6.2 遗留风险（需要真机/后续确认）

1. **`set_local_description` 是否等待 gather 完成**（决定 P1-2/P1-3 的实际收益）。这是 2.1 里唯一无法静态断定的关键点。
2. **`buffered_amount` 的语义**：webrtc-rs 返回的是 SCTP 发送缓冲还是未确认队列，直接决定 `queued_ms` 是否是有效拥塞信号。若语义偏差，AIMD 的阈值需要重标定。
3. **多主控端并发**（P2-8）：当前静态全局状态会让第二路会话行为异常，非并发场景下不可见。
4. **文件传输换通道（P0-4）** 需要 app 前端与 client 同时发版，属于本报告中回归面最大的一项，建议独立排期。
5. 本报告未评估 `android/` 与 `app/` 的 UI 线程模型，相关结论仅限 `client/` 内核。

---

## 附：一句话优先级

**先修 5 个确定性缺陷（P0，均不碰协议）→ 加 9 个建连/发送埋点把数字量出来 → 再动 relay 等待、STUN 默认值、cpal 关键路径这三处"确定性的延迟浪费" → 最后才做 FEC 与硬件编码这类机制级改造。** 任何涉及 `WsMsg` 变体或 `media` 帧头的改动，都必须走 §5 的双副本流程，且服务端先上线。
