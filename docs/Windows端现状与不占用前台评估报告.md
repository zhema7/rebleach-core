# Rebleach Windows 端现状与「不占用被控端前台」实现路径评估

> 版本基线：rebleach-core 0.4.2（main 分支工作区）
> 评估方式：仓库只读静态分析（Linux 沙箱，无法运行 Windows API）+ 公开文档核对。
> 本报告**未修改任何既有仓库文件**，仅新增本报告；所有涉及运行行为的结论均标注了「需真机验证」。
> 评估日期：2026-12-16

---

## 0. 结论摘要（先看这一段）

| # | 结论 | 依据 |
|---|---|---|
| 1 | **文档宣称的「WGC → DXGI → GDI 三级降级」与代码不一致**：`start_wgc()` 是死代码，从未被调用，实际链路是 **DDA → GDI 两级**（中间注释明确写着「WGC 已跳过，本机固定 0x80070424」）。 | `client/src/capture/windows.rs:220-300`、`:398`（全仓库无调用点）；`README.md:36,53` |
| 2 | 采集侧「GPU 下采样」已落地且设计合理（ID3D11VideoProcessor 缩放到编码尺寸 + 常驻 staging），但**每帧仍强制 `Map` 回读 1080p BGRA（≈8.3MB，30fps ≈ 250MB/s）**，且 Map 是同步阻塞点；DDA 提供的 DirtyRects/Pointer 元数据完全未用。 | `windows.rs:1102-1154`、`:823-877` |
| 3 | **锁屏/解锁循环可能不可逆降级到 GDI**：DDA 线程在安全桌面上 `ACCESS_LOST` → 重建失败 → `DDA_FAILS` 全局计数 +1，累计 2 次后**本进程永久跳过 DDA**；而 GDI 兜底能出帧就再也不会自动升回 DDA。 | `windows.rs:17-20`、`:311-313`、`:900-934`；`video.rs:262-287` |
| 4 | **输入侧是「全局输入」，不是「后台输入」**：注入走 enigo/SendInput，作用于**当前输入桌面**，必然与本机用户抢鼠标、抢焦点。这不是参数问题，是设计前提问题。 | `control.rs:84-177`、`:346-381`；Microsoft 行为说明见 §3.2 |
| 5 | 真正能做到「被控端前台零干扰」的路径只有三条：**① 窗口级后台控制（WGC 窗口捕获 + PostMessage/UIA 注入）**、**② 独立会话（Server/多会话 RDP、AVD）**、**③ 独立虚拟机/云主机**。在 Windows 10/11 客户端 OS 的**同一会话**内，用 SendInput 操作「另一个桌面」在事实与文档上都不成立。 | §3.2、§3.3 |
| 6 | 当前虚拟屏（usbmmidd）+ DDA 组合的定位应改口径：它是**「采集不打扰」**能力，不是「操作不打扰」能力。宣传与产品承诺需要区分，否则现场必然投诉。 | §2.6、§3.3 方案 A |
| 7 | 高风险面集中在三处：**复制 winlogon.exe 令牌**（EDR 高危行为）、**自签根证书写入 Root 存储 + ProgramData 授权 Users 可写**（提权与配置篡改面）、**第三方 usbmmidd 驱动的版权与签名**（不可随仓库分发，Win11 24H2 签名策略收紧）。 | `child.rs:695-771`；`nsis/agent-hooks.nsh:16-30`；`virtual-display/README.md` |

---

## 1. 评估范围与方法

### 1.1 覆盖范围

| 子系统 | 主要文件 | 本次是否逐行核对 |
|---|---|---|
| 采集 | `client/src/capture/windows.rs`、`capture/mod.rs`、`desktop.rs` | 是（全文） |
| 编码/传输 | `client/src/video.rs`、`media.rs`、`session.rs`（采集管线部分） | 是 |
| 输入注入 | `client/src/control.rs` | 是（全文） |
| 服务/会话派生 | `app/src-tauri/src/service.rs`、`child.rs`、`agent.rs` | 是（全文） |
| UIAccess | `app/ui-shim/*`、`app/src-tauri/uiaccess.manifest`、`child.rs` | 是 |
| 打包 | `app/src-tauri/nsis/agent-hooks.nsh`、`tauri.agent.conf.json` | 是 |
| 虚拟屏 | `app/src-tauri/src/virtual_display.rs`、`resources/virtual-display/*` | 是 |
| AI/computer use | `app/src-tauri/src/ai/tools.rs`、`ai/vision.rs` | 是 |

### 1.2 方法与边界

- Linux 沙箱内**只能做静态分析和跨平台检查**：`cargo check` 只能验证非 Windows 目标；所有 Win32/WinRT 行为结论均来自代码语义 + 微软公开文档 + 仓库内现场注释（注释里带了错误码，可信度较高但属单机经验）。
- 标注约定：
  - **【事实】**：有代码或官方文档直接支撑；
  - **🔶 需真机验证**：依赖具体 GPU/驱动/系统版本/会话状态，静态无法定论；
  - **【推断】**：基于事实的工程判断，可能被真机结果推翻。

---

## 2. 现状梳理

### 2.1 采集链路

#### 2.1.1 实际调用链（与文档的差异）

```
capture::Capture::start_for(monitor)            client/src/capture/windows.rs:220
  ├─ ACTIVE_STOP：停掉上一个后端（全局单例）      :222-227
  ├─ enumerate() + 虚拟屏排序（物理屏优先）        :229-243
  ├─ start_dda()            ← 实际第一级          :310
  │    └─ 失败 → sleep 1.5s → start_dda() 再试一次 :275-286
  ├─ （WGC 被显式跳过，仅 warn 一行）             :289-292
  └─ start_gdi()            ← 实际第二级，兜底    :522
```

**【事实】`start_wgc()`（`windows.rs:398-518`）没有任何调用点**，且模块头注释（`:1-4`）、`capture/mod.rs:2`、`README.md:36/53` 仍按「WGC 三级」描述。这是**文档与实现的第一优先级不一致项**：值班排障时会按错误的心智模型定位问题。

**【事实】代码内给出的现场理由是**：RTX 3080 + Win11 + 虚拟显示器共存时，`CreateForMonitor` 固定返回 `0x80070424`（`ERROR_SERVICE_DOES_NOT_EXIST`），因此「无例外地注定失败，不再浪费启动时间」。同类现象在 `:408-410` 也有注释：IDD 虚拟显示器上 WGC 不被支持。
**🔶 需真机验证**：该结论是在单机、单驱动版本、单系统版本上得出的，且当时系统上同时存在 usbmmidd 与 4K TV。`0x80070424` 更像是「某个依赖组件/服务缺失」而不是「WGC 在 IDD 上永久不可用」，直接删除一级后端属于**用一次现场故障换掉整条降级链**，风险不可接受。

#### 2.1.2 各后端关键点

| 维度 | DDA（`start_dda` / `dda_loop`） | GDI（`start_gdi` / `gdi_grab`） | WGC（`start_wgc`，未启用） |
|---|---|---|---|
| 帧驱动 | `AcquireNextFrame(16ms)` 事件驱动，静止桌面靠超时轮询 | 固定 40ms 定时 `StretchBlt` | `FrameArrived` 回调（仅画面变化时出帧） |
| 缩放 | GPU（ID3D11VideoProcessor）→ 编码尺寸 | GPU 无关，`StretchBlt(HALFTONE)` CPU 缩放 | 同 DDA（GPU） |
| 回读 | 常驻 staging `Map(READ)` 同步回读 | DIB Section 直接 CPU 写 | 常驻 staging `Map(READ)` |
| 安全桌面 | 复制会话失效（`ACCESS_LOST`），由 `recv_timeout` 切 GDI 快照兜底（`windows.rs:588-596`） | 线程 `SetThreadDesktop` 到输入桌面后可直接抓（需 SYSTEM） | 完全不出帧 |
| 静态画面 | 无帧 → 上层 2fps 保活重发（`video.rs:531-549`） | 持续出帧（浪费 CPU） | 无帧 → 首帧 GDI 兜底 |
| 失效处理 | 重建限速 500ms、单次最多试 3×400ms、累计 >10 次放弃 | 失败日志 5s 节流 | — |

#### 2.1.3 关键参数

| 参数 | 值 | 位置 | 评价 |
|---|---|---|---|
| 编码宽度上限 | 1920（可按主控端 640~原画调整） | `video.rs:1107`、`target_size:1112` | 合理；1440p/4K 会被压到 1920 宽，文字锐度取舍明确 |
| 目标帧率 | 30fps 基线；降级档 15/10fps | `video.rs:14-22`、`DEGRADE_FPS_CAPS:172` | 合理 |
| 码率 | 默认 2Mbps；AIMD 150kbps~8Mbps | `video.rs:168`、`adapt_bitrate:1029` | 合理，但 2Mbps/1080p 对文字场景偏低 |
| 编码器 | openh264 Baseline / `CameraVideoRealTime` / Bitrate RC / `skip_frames(true)` | `video.rs:763-777` | 软编 + 关屏幕内容工具，属于 CPU 受限下的妥协 |
| GOP | 强制 2s IDR（<1Mbps 时 5s） | `video.rs:631-637` | 弱网尖峰与自愈之间的折中 |
| 背压 | 队列积压折成 250ms 时间窗，超水位编码前丢帧 | `video.rs:96-98`、`:609-621` | 设计正确（编码前丢，避免参考链断裂） |
| 自愈 | 6s 无出帧 → 重建；60s 内 3 次 → 进程自杀重启 | `video.rs:225-259`、`:292-324` | 偏激进，但现场价值高 |

#### 2.1.4 采集侧风险清单

| 编号 | 风险 | 影响 | 证据 | 判定 |
|---|---|---|---|---|
| R-C1 | WGC 后端被移出链路 | 在 DDA 不可用（IDD、部分虚拟化/远程会话、驱动异常）又不想用 CPU GDI 的机器上，没有中间档可用；也无法用 WGC 做「窗口级捕获」 | `windows.rs:289-292`、`:398` | 【事实】 |
| R-C2 | `DDA_FAILS` 是**进程级粘性**计数，成功后不清零 | 锁屏/UAC/休眠唤醒几次后可能永久走 GDI（CPU 采集），直到托盘进程重启；现场表现为「一夜之间变卡、分辨率没变但画质变差」 | `windows.rs:17-20`、`:311-313`、`:904`、`:932` | 【事实】机制；🔶 触发频度需真机验证 |
| R-C3 | GDI 兜底不会自动回切 DDA | 同上，降级不可逆 | `video.rs:262-287`（仅在出错/命令时重建） | 【事实】 |
| R-C4 | 每帧同步 `Map` 回读 | 1080p BGRA ≈8.3MB/帧，30fps ≈250MB/s；`Map` 会等待 GPU 完成，GPU 被占满时直接拉长帧时间（代码已有 >100ms 告警） | `windows.rs:829-844`、`:1132-1151` | 【事实】 |
| R-C5 | 未使用 DDA 增量元数据 | `DirtyRects`/`MoveRects` 可显著降低静止/小区域更新的编码开销，当前全部按全帧处理 | `windows.rs:823-877` 无 `GetFrameDirtyRects` | 【事实】 |
| R-C6 | 未处理光标 | DDA 的 `PointerPosition`/`GetFramePointerShape` 未使用，WGC 还显式关了光标（`:484`） | 同上 | 【事实】对 AI/computer use 影响大（见 §2.7） |
| R-C7 | 虚拟屏识别用启发式（`USB\VID_*` 一律虚拟） | USB-C 扩展坞/便携屏可能被误判为虚拟屏，导致「优先物理屏」排序错误、UI 显示 💻 | `windows.rs:94-135` | 【事实】规则；🔶 误判率需真机抽样 |
| R-C8 | 全局单采集锁 `ACTIVE_STOP` | 同一进程内无法并行采两块屏；多会话/多主控端场景受限 | `windows.rs:15`、`:222-227` | 【事实】 |
| R-C9 | 首帧依赖 GDI 兜底 | 静止桌面/IDD 上首帧可能来自 `StretchBlt`，颜色/缩放与后续 DDA 帧不一致（HALFTONE vs GPU） | `windows.rs:600-614` | 【推断】 |
| R-C10 | 采集线程无 D3D 设备丢失处理 | TDR/驱动更新后 `device removed` 只能靠上层 6s 看门狗重建 | `windows.rs:955-971` | 【推断】 |

### 2.2 编码与传输

- **【事实】CPU 编解码是当前唯一路径**：`openh264 0.8`，`Baseline`、`Complexity::Low`、`CameraVideoRealTime`（注释说明 `ScreenContentRealTime` 在本机 1080p 单帧 39ms，故放弃）。`video.rs:492-498`。
- **【事实】码率变化靠重建编码器**（openh264 0.8 不支持运行中改码率），阈值 8%，上升 10s/下降 2s 限速，重建后强制 IDR。`video.rs:552-599`。
- **【事实】BGRA→I420 是手写多线程转换**，按色度行分带，worker 降到 `BELOW_NORMAL`。`video.rs:1125-1176`。
- **【事实】传输是 DataChannel 分片 + 1100B + 令牌桶 pacing**，队列深度 2、drop-oldest 优先保关键帧。`video.rs:887-1023`、`media.rs`。
- **【事实】主控端侧 AI 截图有独立旁路解码缓存**（`ai/vision.rs`），仅在 AI 请求时激活，限制 ~4fps 解码，避免长期占 CPU。设计良好。

**风险**
| 编号 | 风险 | 说明 |
|---|---|---|
| R-E1 | 软编 + 关屏幕内容工具 → 文字/细线在 2Mbps 下明显糊 | 与「远程工作站」定位冲突；建议评估屏幕内容模式 + 更高码率，或硬件编码 |
| R-E2 | 8Mbps 下 2s 周期 IDR 造成周期性带宽尖峰 | 已用 5s 缓解慢链路；可考虑场景自适应 GOP |
| R-E3 | BT.601 full-range 但码流未写 VUI 色彩信息 | 与自家播放器自洽，但第三方解码器/录制可能偏色 |
| R-E4 | `skip_frames(true)` 静默丢帧，统计里只体现为 `skipped` | 排障时容易误判为网络丢帧 |

### 2.3 输入注入

#### 2.3.1 现状要点

1. **单线程串行注入**：键鼠/剪贴板/解锁共用一条 `rebleach-input` 线程（`control.rs:84-177`），原因是「Tokio worker 持有窗口/钩子后无法切换桌面」，这个约束是对的。
2. **桌面附着策略**：`attach_for_injection()` 依次尝试 Winlogon（有 LogonUI/LockApp 窗口才用）→ `OpenInputDesktop` 名字 → Default（`desktop.rs:228-270`）。访问掩码含 `DESKTOP_JOURNALPLAYBACK(0x0020)`，注释引用了「SendInput 返回成功但被静默丢弃」的经典坑（`desktop.rs:28-44`）。
3. **线程污染自毁**：附过 Winlogon 的线程回到 Default 后 SendInput 会永久失败，因此线程主动退出重建（`control.rs:166-171`、`:30-55`），并由剪贴板轮询检测解锁后 `reset_input_thread()`（`session.rs:159-175`）。
4. **坐标映射**：主控端发编码帧坐标 → `map_point()` 乘缩放比 + 叠加显示器原点（`control.rs:251-261`），映射在采集线程启动时写入（`video.rs:361-368`）。
5. **按键映射**：ASCII 可打印字符走 `VkKeyScanW` → `Key::Other(vk)`，避免 `KEYEVENTF_UNICODE` 导致 Ctrl+C 之类快捷键失效（`control.rs:392-411`）；`KeyUp` 不再顺带松修饰键（`:372-377`），修复了 Shift 组合键问题。
6. **解锁流程**：`sas.dll!SendSAS` 唤醒凭据页 → Ctrl+A/Delete 清空 → 逐字符 VK 注入（含 Shift 表）→ Enter → 1.2s 后看输入桌面是否切走（`control.rs:749-903`）。
7. **无触控/笔注入**：协议与实现都没有 `SendInput` 的 `TOUCH`/`PEN` 分支。

#### 2.3.2 输入侧风险清单

| 编号 | 风险 | 影响 | 证据 |
|---|---|---|---|
| R-I1 | **SendInput 是全局输入**：作用于当前输入桌面，会移动本机光标、改变焦点 | 直接违反「不占用前台」目标；本机用户与远程操作必然互斥 | `control.rs:346-381`；官方行为见 §3.2 |
| R-I2 | 混合 DPI / 进程 DPI 感知级别不明确 | 若进程为 DPI-unaware，绝对坐标会被系统虚拟化，跨屏/高 DPI 下出现固定偏移 | 无显式 `SetProcessDpiAwarenessContext`；manifest 只在 ui-shim 上（`uiaccess.manifest:17-18`）🔶 需真机验证 |
| R-I3 | UIPI 阻断 | 向更高完整性级别窗口（管理员程序、UAC 保护进程）注入被丢弃；UIAccess 只是部分缓解 | `control.rs:101-135`（失败仅 warn）🔶 |
| R-I4 | 无输入合并/去抖 | 高频 MouseMove 逐条 `send` 到输入线程，弱网下队列堆积 | `control.rs:288-344` |
| R-I5 | 键盘布局依赖 | `VkKeyScanW` 按当前布局映射，非美式布局/输入法状态下字符可能错位 | `control.rs:403-411` 🔶 |
| R-I6 | 注入线程重建竞态 | `reset_input_thread()` 置死标记与并发 `submit()` 之间可能丢一条命令 | `control.rs:57-82` |
| R-I7 | 解锁依赖密码明文经 DataChannel 传输 | 安全审计问题（协议层未加密之外的应用层处理） | `control.rs:308-313`；`protocol.rs` |
| R-I8 | 无相对鼠标/原始输入 | 游戏、3D、部分绘图软件不可用 | 无对应实现 |

### 2.4 服务 / 会话派生 / UIAccess

#### 2.4.1 现状

```
SCM → rebleach.exe --service（Session 0, LocalSystem）        service.rs:41-115
  ├─ run_headless()：明确「不在 session 0 采集」               agent.rs:591-634
  │    （tray 存活 → 退避；tray 不在 → 只等待，不接管会话）
  └─ child_monitor()：5s 巡检，退避 5s→30s                     service.rs:121-141
        └─ active_session_id() = WTSGetActiveConsoleSessionId
              （失败时枚举 WTS，取 Active/Connected 的最小 ID） service.rs:163-188
        └─ spawn_tray_in_session(sid)                          child.rs:849-983
              ├─ 1. winlogon.exe 令牌（锁屏期间存在）           child.rs:695-771
              ├─ 2. SYSTEM 令牌 + TokenSessionId=sid            child.rs:897-951
              │      + DESKTOP_JOURNALPLAYBACK
              └─ 3. 用户令牌（WTSQueryUserToken / explorer.exe）
                     ├─ 提升关联令牌（TokenLinkedToken）        child.rs:237-306
                     └─ 派生 rebleach-ui.exe（UIAccess shim）   child.rs:351-434
                           └─ cmd.exe /c start（走 ShellExecute 才授予 UIAccess）
```

**PID 握手**：`%ProgramData%\Rebleach\tray-system.pid`；`TrayPidGuard` 只删自己写的 PID（`child.rs:39-62`）；`is_alive_rebleach()` 校验镜像名防 PID 复用（`:67-97`）；`is_system_process()` 防服务误杀自己派生的 SYSTEM 托盘（`:134-176`）；`claim_single_instance()` 用 `Local\` 会话级互斥（`agent_app.rs:53-75`）。这套「服务↔托盘」握手在同类产品里属于做得比较细的。

**UIAccess**：清单只在 `rebleach-ui.exe` 上（`app/ui-shim/build.rs:1-7`），`requestedExecutionLevel asInvoker uiAccess="true"`（`uiaccess.manifest:8-14`）；NSIS 安装自签根证书到 `Root` + `TrustedPublisher`（`agent-hooks.nsh:23-27`）。设计意图正确（SCM 拒绝带 uiAccess 清单的服务 exe）。

#### 2.4.2 风险清单

| 编号 | 风险 | 说明 |
|---|---|---|
| R-S1 | **复制 winlogon.exe 令牌**（`child.rs:695-771`） | 学术上可行、产品上高危：需要 `SeDebugPrivilege` 打开系统进程、复制其主令牌；EDR/杀软常直接判黑；微软不承诺此路径稳定性；一旦被安全软件拦截，锁屏注入整体失效 |
| R-S2 | 服务令牌一次性启用 5 个特权（`SeTcbPrivilege`、`SeDebugPrivilege`、`SeAssignPrimaryToken`、`SeIncreaseQuota`、`SeImpersonate`）`child.rs:866-871` | 最小权限原则缺失；建议按路径即时启用/用完即关 |
| R-S3 | 单会话限制 + 只认 console 会话（`service.rs:163`） | 快速切换用户、RDP 登录、远程会话接管时，托盘可能留在旧会话；`WM_WTSSESSION_CHANGE` 未注册，切换后不重建 |
| R-S4 | 服务与托盘可能同时上线 | 依赖 `tray_alive()` 退避 + 服务端 `Evict`；托盘刚死、服务刚上线窗口期内可能双连接 |
| R-S5 | 自签根证书写入 **Root** 存储（`agent-hooks.nsh:26`） | 等于给该证书签发者「全系统信任」；私钥一旦泄露影响面极大。UIAccess 校验只需要受信任的发布者链（`TrustedPublisher` + 证书链可达受信根），可改为只入 `TrustedPeople`/`TrustedPublisher` 并配合企业部署 |
| R-S6 | `%ProgramData%\Rebleach` 授权 Users 组 `(OI)(CI)(M)`（`agent-hooks.nsh:20-21`、`agent.rs:130-148`） | 任一标准用户可改写 `agent.json`（服务器地址/设备 ID）与日志；设备 ID 被改会导致主控端 TOFU 失效，服务器地址被改可做钓鱼中转 |
| R-S7 | 服务未做 SCM 权限加固 | 未设置 `SERVICE_SID`、未限制 `sc sdset`；本地用户可尝试 stop/start/改配置 |
| R-S8 | 静默 updater 以 perMachine 服务/托盘身份运行（`agent_app.rs:18-46`） | 更新包一旦被投毒即为 SYSTEM 代码执行；建议校验签名 + 固定更新源 |
| R-S9 | 日志落盘无脱敏 | 解锁口令、剪贴板内容、截图路径可能进 `%ProgramData%\Rebleach\rebleach.log` |

### 2.5 NSIS 打包

**【事实】安装顺序**：停旧服务/杀进程（`agent-hooks.nsh:7-14`）→ 授权数据目录 → 装证书 → 迁移身份密钥 → 注册并启动服务 → 安装 usbmmidd 并插第一块虚拟屏（`Sysnative` 取 64 位 PowerShell）→ 重启服务（`:16-54`）。卸载：卸服务 + 删证书（`:56-62`）。

**风险**
| 编号 | 风险 | 说明 |
|---|---|---|
| R-N1 | 安装即装内核显示驱动 | usbmmidd 属第三方 UMDF/IDD；Win11 24H2 对驱动签名与「未通过 WHQL」的拦截更严；安装失败会留下半装状态 |
| R-N2 | 无失败回滚 | `ExecWait` 各步失败仅继续；服务已注册但 exe 被占用、驱动已入库但设备未建等中间态无法自动清理 |
| R-N3 | `taskkill /f` 时机早于服务停止确认 | 覆盖安装时若服务未真正停止，文件替换失败（有 `Sleep 1500` 缓解，但非确定性） |
| R-N4 | 证书删除按名称匹配（`-delstore Root "Rebleach UIAccess"`） | 证书 Subject 变更即删不掉，残留受信根 |
| R-N5 | 卸载不删虚拟屏设备节点与 DriverStore 中的驱动包 | 残留在「设备管理器」里，重装时易冲突 |

### 2.6 虚拟屏（usbmmidd）

#### 2.6.1 现状

- **探测**：`pnputil /enum-devices /class Display` 文本里出现 `ROOT\DISPLAY\` 或 `USB\VID_` 即判为 usbmmidd（`virtual_display.rs:349-362`、`:417-430`）。
- **插/拔**：统一走 `PlugMonitor.ps1`，`IOCTL_PLUG = 2307084`，GUID `{B5FFD75F-...}`，`cmd 0x10` 插 / `0x00` 拔，4 字节输入缓冲（`PlugMonitor.ps1:57,104-112`）。Rust 侧已放弃并行维护 `DeviceIoControl` 实现（`virtual_display.rs:382-392`）。
- **安装**：`Install-VirtualDisplay.ps1` 用 `pnputil` 入库 → 从 DriverStore 找带哈希的 INF → SetupAPI 建 `ROOT\DISPLAY` 设备节点 → `UpdateDriverForPlugAndPlayDevicesW` → 插屏（`Install-VirtualDisplay.ps1:43-148`）。
- **排布**：`QueryDisplayConfig` + `SetDisplayConfig` 把虚拟屏贴到物理屏右边缘（`virtual_display.rs:440-577`），绕开会被 IDD 驱动回滚的 `ChangeDisplaySettingsEx`。
- **无显示器兜底**：`ensure()` 在枚举为空时装驱动并自动插一块 1920x1080（`virtual_display.rs:145-205`）。

#### 2.6.2 风险清单

| 编号 | 风险 | 说明 |
|---|---|---|
| R-V1 | **驱动不可随仓库分发** | 仓库只提交脚本，驱动需自行获取（`resources/virtual-display/README.md:10-22`）。许可证（Amyuni usbmmidd）是否允许商业再分发必须先法务确认，否则安装包不能内置 |
| R-V2 | 分辨率参数被忽略 | `add_virtual_displays(w,h)` 实际只用驱动 INF 预设模式表（`virtual_display.rs:379-381`），协议里的 `width/height` 只是日志，主控端 UI 会「显示成功但没生效」 |
| R-V3 | 删除按 FIFO，不按 index | `remove_virtual_display(index)` 直接 `plug(false)`，多虚拟屏时可能拔错（`virtual_display.rs:405-414`） |
| R-V4 | DDA 在 IDD 上可能长时间无帧 | 代码注释已承认「虚拟屏静止时不产生呈现帧」（`windows.rs:232-242`）；配合 R-C2 会进一步劣化 |
| R-V5 | 依赖 PowerShell 兜底 | 执行策略、AppLocker、杀软、WOW64 重定向都可能让 `PlugMonitor.ps1` 失败（脚本内已做 `Sysnative`/cbSize 兼容） |
| R-V6 | 每块虚拟屏占用 GPU/合成资源 | 多块 4K 虚拟屏在集显机器上可能拖慢主屏；缺少上限与性能保护 |
| R-V7 | `USB\VID_*` 判定过宽 | 与 R-C7 同源：真实 USB 显示器会被当成虚拟屏 |

### 2.7 AI / computer use 接口现状

- 工具面：`rb_status / rb_list_monitors / rb_switch_monitor / rb_screenshot / rb_click / rb_move / rb_scroll / rb_type / rb_key / rb_clipboard_get/set / rb_exec / rb_wait / rb_done`（`ai/tools.rs:60-233`），带风险分级与审批（`:235-262`）。
- 截图：走视频帧旁路解码（`ai/vision.rs:193-237`），坐标映射回原始帧（`:178-191`），并在动作后等待「动作之后的新帧」才返回（`:203-224`），避免 AI 拿旧画面自证成功。
- 全部能力都建立在**「当前观看的那一块屏 + 全局键鼠」**之上，因此天然继承 §2.3 的「占用前台」问题，且缺少：
  1. 窗口枚举/窗口截图（只能整屏）；
  2. 光标位置与形状（AI 无法判断当前指针在哪，grounding 容易错）；
  3. 后台/隐藏窗口操作；
  4. 输入结果的结构化回执（当前只有 accepted，不含前台 hwnd/焦点变化）。

---

## 3. 「不占用被控端前台」方案研究

### 3.1 先定义「前台」：三个不同层次，别混为一谈

| 层次 | 含义 | 现有实现是否占用 |
|---|---|---|
| L1 输入桌面（Input Desktop） | 系统当前接收键鼠的桌面（Default / Winlogon / Screen-saver） | **占用**：SendInput 只作用于它 |
| L2 前台窗口 / 焦点 | `GetForegroundWindow()`、焦点线程、Z 序 | **占用**：点击必然激活目标窗口 |
| L3 可见屏幕 | 物理显示器上用户看到的像素 | **不占用**：采集只读；虚拟屏可放在用户看不到的位置 |

现在产品承诺的「远程增删虚拟屏」实际只解决了 **L3 的采集侧**；键盘鼠标仍会抢 L1/L2。**「不占用前台」的验收标准必须写成：注入期间本机 `GetForegroundWindow()` 不变、`GetCursorPos()` 不变、用户本地输入不被吞**。按这个标准，现状是 **不达标**。

### 3.2 Windows 的硬约束（先承认物理事实）

1. **同一时刻只有一个输入桌面，且只有输入桌面有像素。**
   > "only one Desktop is allowed to receive input from the user at a time… the input desktop is also the only desktop that will allow you to access the pixels of the display from BitBlt because while the screen is not active for input, it basically doesn't exist."
   —— MS 工程师博客（Trials of Working on the WF Designer Test Team）

   推论：**「创建一个隐藏桌面，在里面跑应用再截图」这条路的采集端不成立**（BitBlt 全黑）；WGC/DDA 采的是合成后的显示输出，隐藏桌面不参与合成。

2. **DDA 只能复制「调用进程所在会话」的当前桌面输出；桌面切换/锁屏/UAC 时复制会话失效；访问安全桌面需要 LOCAL_SYSTEM。**
   > `DuplicateOutput` 返回 `E_ACCESSDENIED`："only an application that runs at LOCAL_SYSTEM can access the secure desktop"；`IDXGIOutputDuplication` 文档列出 "Desktop switch / Mode change / DWM on-off / full-screen app" 都会让应用必须释放并重建。
   —— Microsoft Learn: `IDXGIOutput1::DuplicateOutput`、`IDXGIOutputDuplication`

3. **SendInput 只对「输入桌面」生效；不是输入桌面时会被静默忽略，除非该桌面授予 `DESKTOP_JOURNALPLAYBACK`。**
   > "SendInput will just ignore our actions if the calling thread of the API is not the active desktop, and if we have no journal playback access to that desktop."
   —— sysadmins.lv（前 MS 工程师博客，仓库 `desktop.rs:28-44` 也引用同一结论）

   推论：**「不切换输入桌面，把键鼠注入到另一个桌面」在常规权限下不成立**；即便用 journal playback 打通，目标桌面没有合成、没有像素，AI 看不到结果。

4. **Windows 10/11 客户端 OS 只允许一个会话**；RDP 登录会顶掉/锁住控制台会话。
   > "If the terminal server … is a Windows client system (such as Windows 10 or Windows 11), it only supports one simultaneous session"；"you will be logged out of the local session"。
   —— Microsoft Q&A / Community

   推论：**在同一台客户端 OS 上用「RDP 回环到第二个用户会话」实现后台工作区，必然打扰本地用户**（本地屏幕被锁）。只有 Windows Server / AVD / 多会话 SKU 才没有这个限制。

5. **WGC 能捕获被遮挡的窗口**（基于 DWM 合成表面，不是屏幕矩形），但**显示器捕获**仍是采「显示输出」，且去边框需用户同意（`GraphicsCaptureAccess.RequestAccessAsync(Borderless)` + `graphicsCaptureWithoutBorder` capability）。
   —— Microsoft Learn: `GraphicsCaptureSession.IsBorderRequired`；WGC 窗口捕获「无视遮挡」的工程实践广泛存在（如 `wgc-python` 文档对比 BitBlt/PrintWindow）

   推论：**窗口级捕获是「不抢前台也能看到内容」的唯一低成本路径**。

### 3.3 六条可行路径逐条评估

#### 方案 A：同会话 + 虚拟显示器（现状能力）

- **做法**：usbmmidd 插一块用户看不到的虚拟屏 → DDA 采它 → 主控端只看这块屏。
- **采集**：可行（🔶 但 IDD 静止无帧、DDA 拒绝/无帧需逐驱动验证）。
- **输入**：**不可行**。SendInput 仍打到输入桌面，光标会跑到用户屏幕上、焦点会被抢。
- **权限**：管理员装驱动；采集进程需在用户会话内。
- **定位**：**「看」不打扰，「动」打扰**。适合无人值守/夜间批处理，不能作为「并行办公」卖点。

#### 方案 B：同会话 + 隐藏桌面（CreateDesktop + SetThreadDesktop）

- **采集**：**不可行**（§3.2-1：非输入桌面没有像素；DDA/WGC 采的是合成输出）。
- **输入**：理论上可用 journal playback + 该桌面上的目标进程消息循环，但**看不到结果就无法闭环**。
- **结论**：**不建议投入**。只适合「不需要看画面」的纯自动化（那是 UIA/COM 自动化的领域，不是 computer use）。

#### 方案 C：窗口级后台控制（推荐作为主线三的近期落点）

- **做法**：
  1. 采集：`GraphicsCaptureItem::CreateForWindow(hwnd)`（WGC 窗口捕获，基于 DWM 表面，**被遮挡也能采**）；降级用 `PrintWindow(hwnd, PW_RENDERFULLCONTENT)`。
  2. 输入：优先 UIA 模式（`InvokePattern`/`ValuePattern`/`TextPattern`/`ScrollPattern`），其次 `PostMessage(WM_*BUTTON*/WM_KEY*)` 到目标 HWND，最后才是「激活窗口 + SendInput」。
  3. 坐标：一律用**窗口客户区坐标**（`ScreenToClient`），不涉及虚拟桌面原点。
  4. 闭环：截图仍走现有 `FrameCache` → JPEG → AI；把「窗口 hwnd + 客户区尺寸」写进截图元数据。
- **可行性**：高。不需要新驱动、不需要独立会话、不需要 SYSTEM 特权。
- **限制（必须写进产品说明）**：
  - 提升完整性级别的窗口（以管理员运行的程序）**无法**被 PostMessage/UIA 操作（UIPI）；需要同 IL 或 UIAccess 辅助进程。
  - 最小化窗口：WGC 窗口捕获会失败/黑屏；`PrintWindow` 可能仍可用（🔶 逐应用验证）。
  - 独占全屏/DirectX 游戏、部分反作弊、部分 Java/Qt 自绘控件：消息注入无效。
  - 输入法文本、拖拽、悬停 tooltip、右键菜单（弹出窗口属于另一个 HWND）需要额外处理。
  - 只能操作「单个窗口」，跨窗口工作流（复制粘贴、拖拽到资源管理器）仍会触碰前台。
- **权限**：普通用户即可；管理员程序需要 UIAccess（复用现有 `rebleach-ui.exe` 思路，但**不需要** winlogon 令牌）。
- **对 AI 的收益**：可并行、可多窗口、可后台，且**本机用户完全无感**。

#### 方案 D：独立会话（RDP 回环 / Windows Server 多会话 / AVD）

- **做法**：在 Server/多会话环境创建第二个用户会话，被控桌面由 IDD 提供，采集/输入全部发生在这个会话里；宿主控制台会话不受影响。
- **可行性**：Windows Server / AVD / Windows 365：**成熟、主流**。Windows 10/11 客户端：**不可行**（§3.2-4，单会话）。
- **权限/成本**：RDS CAL、域/AD 或本地多用户配置、多会话组策略；GPU 需 GPU-P/RemoteFX vGPU 或独立卡。
- **结论**：**面向企业版/私有云的产品形态**，不是单机安装包能交付的。

#### 方案 E：独立虚拟机 / 云主机

- **做法**：Hyper-V / 云主机里跑一个 Windows，AI 完全在 VM 内操作；宿主（被控端）只负责显示 VM 窗口或干脆不显示。
- **可行性**：**最高隔离、零打扰**，也是 OpenAI Operator / Anthropic computer-use 类产品的真实形态（浏览器/桌面跑在云端沙箱）。
- **限制**：虚拟化必须开启（与部分安全软件/游戏反作弊冲突）、GPU 共享（GPU-P）配置复杂、Windows 授权、镜像与快照管理、磁盘/内存开销。
- **结论**：**主线三的长期形态**；单机「轻量」场景可用 Windows Sandbox 做一次性任务（不持久、无 GPU）。

#### 方案 F：混合（虚拟屏 + 窗口级后台 + 可选隔离）

- 对普通办公应用：方案 C（零打扰、零额外基础设施）。
- 对需要完整桌面/多窗口/提权应用：方案 A 的虚拟屏作为「第二工作区」，但必须**明确告知本机用户「远程操作期间鼠标会被接管」**；或升级到方案 D/E。
- 这是最务实的产品分层：**标准版 = C；专业版 = A + 明确接管提示；企业版 = D/E**。

### 3.4 方案对比

| 维度 | A 虚拟屏 | B 隐藏桌面 | C 窗口级 | D 独立会话 | E 虚拟机 |
|---|---|---|---|---|---|
| 采集可行性 | 高（IDD 需验证） | **不可行** | 高（WGC 窗口） | 高 | 高 |
| 输入可行性 | 全局（打扰） | 理论可行/无法闭环 | 中高（应用相关） | 高 | 高 |
| 前台零干扰 | 否 | 是 | **是（对本机用户）** | 是 | 是 |
| 需要新驱动 | 是（usbmmidd） | 否 | 否 | 否（需 IDD） | 否 |
| 需要特权 | 管理员装驱动 | SYSTEM | 普通用户 | 管理员/域 | 虚拟化管理员 |
| 兼容性风险 | 驱动签名/版权 | 极高 | 中（UIPI/最小化/自绘） | 低 | 低 |
| 交付成本 | 低 | 低但无价值 | **低** | 高（许可/运维） | 高 |
| 适合场景 | 无人值守、第二工作区 | 纯自动化（不用它） | AI/办公并行 | 企业多用户 | 云工作站/AI 沙箱 |

### 3.5 与主流做法对比

| 产品/形态 | 「不占用前台」怎么做的 | 对我们的启示 |
|---|---|---|
| Windows RDP / Windows 365 / AVD | 会话隔离 + 每会话独立桌面与输入队列；控制台会话可保持登录 | 真正的隔离只能靠会话/虚拟化，不能靠 API 技巧 |
| TeamViewer / AnyDesk / RustDesk | 同会话采集 + 全局 SendInput；「隐私模式」用虚拟屏**黑掉本机物理屏**，本质是「把本机用户挡在外面」，不是「与用户并行」 | 我们当前路线与它们同源，宣传口径不要越界 |
| Parsec / Moonlight | 同会话 + GPU 硬编 + 低延迟；不解决并行 | 采集/编码可借鉴（硬编、dirty rect、光标合成） |
| 云手机 / 云工作站 | 每用户一个虚拟设备/VM + 独立显示输出 | 长期形态 |
| AI computer use（Operator / computer-use 类、Skydive 类开源） | 浏览器或桌面跑在**云端沙箱/VM**里，截图 + 合成输入事件 | 主线三若要求「不占用被控端前台」，**默认应是 VM/独立会话**，而不是在被控端会话里抢输入 |
| Windows MultiPoint / 多指针 | 已停售；Windows 无「第二个独立鼠标指针」概念 | 不要指望「同会话双指针」 |

### 3.6 结论

1. **「同会话 + 现有 SendInput」无法实现不占用前台**，这是 OS 约束（§3.2-1/3），不是实现缺陷。
2. **近期唯一可交付的「零打扰」能力是窗口级后台控制（方案 C）**，且能直接复用现有 H.264/JPEG 截图与 AI 工具链。
3. **虚拟屏（方案 A）应重新定位为「采集不打扰 / 第二工作区」**，并在接管输入时给本机用户明确提示。
4. **真正的并行桌面需要方案 D/E**，属于产品形态决策（许可、运维、成本），必须先于编码投入做商业判断。
5. 专利面：**「虚拟显示器 + 输入重定向 + 会话隔离 + 隐私屏」是远程桌面领域专利最密集的区域**。上述方案 A/D/E 的组合方式与宣传话术在立项前应做 FTO 检索；方案 C（窗口级捕获 + 无障碍/消息注入）相对更「通用技术」，但仍需法务确认。

---

## 4. 优化与改造建议

> 排序原则：先修「会误导排障/会不可逆劣化」的，再修「体验」，最后做「新形态」。每项都给出回滚方式；**默认不改变现有协议语义**。

### P0（本周内可做，低风险、可回滚）

| 编号 | 建议 | 改动点 | 风险/回滚 |
|---|---|---|---|
| P0-1 | **恢复 WGC 为可配置后端**：把 `start_wgc` 接回链路（顺序建议 WGC → DDA → GDI，或按显示器逐个尝试），用环境变量/注册表开关控制；失败原因分类记录（`0x80070424`、`E_INVALIDARG`、IDD） | `capture/windows.rs:220-300`、`:398` | 开关默认关闭=现状；失败仅多花一次建会话时间（<200ms） |
| P0-2 | **修掉 DDA 粘性降级**：`DDA_FAILS` 改为「按显示器 + 时间窗口」计数，成功后清零；GDI 运行 N 分钟或检测到解锁/显示拓扑变化时尝试升回 DDA | `windows.rs:17-20`、`:311-313`、`:900-934`；`video.rs:262-287` | 纯采集侧，失败仍回 GDI |
| P0-3 | **统一文档与代码口径**：README 的「三级」要么补齐实现，要么改成「DDA → GDI（WGC 可选）」 | `README.md:36,53`、`capture/mod.rs:2`、`windows.rs:1-4` | 无代码风险 |
| P0-4 | **显式 DPI 感知**：启动即 `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`，并把 `GetProcessDpiAwareness`/`GetDpiForWindow` 写入日志；鼠标绝对坐标确认使用 `MOUSEEVENTF_VIRTUALDESK` 语义 | `agent_app.rs:77` 前、`control.rs:346-355` | 若 enigo 0.6 不支持 VIRTUALDESK，可在映射层做像素→虚拟桌面归一化；回滚=去掉调用 |
| P0-5 | **安全加固**：自签证书不再入 Root（改 `TrustedPeople` 或企业部署）；`ProgramData\Rebleach` 收紧为 `SYSTEM + 交互用户`，配置文件只读 ACL；日志脱敏（密码/剪贴板不入日志） | `nsis/agent-hooks.nsh:16-30`、`agent.rs:130-148`、`control.rs:308` | 需重新验证 UIAccess 授予路径（🔶 真机）；回滚=恢复旧安装脚本 |
| P0-6 | **虚拟屏能力如实化**：`add_virtual_displays(w,h)` 若驱动不支持参数，协议回包明确「分辨率未生效」；`remove(index)` 改为按 PnP 实例匹配或明确文档化 FIFO | `virtual_display.rs:366-414`、`protocol.rs` | 纯语义修正 |

### P1（1~2 个迭代，需要真机与设计评审）

| 编号 | 建议 | 说明 |
|---|---|---|
| P1-1 | **采集去回读**：DDA 纹理直接输出 NV12 → Media Foundation H.264 MFT（GPU 编码），CPU 软编作为兜底；至少先做「VideoProcessor 输出 NV12 + staging 回读减半」 | 去掉每帧 8.3MB BGRA 回读与 CPU I420 转换；MF MFT 在无硬编的机器上可回退 openh264。改动集中在 `windows.rs:1102-1154` 与 `video.rs:469-777`，协议不变 |
| P1-2 | **DDA 增量与光标**：使用 `GetFrameDirtyRects`/`MoveRects` 决定是否跳过编码；用 `PointerPosition` + `GetFramePointerShape` 合成光标（或至少在帧元数据里带光标坐标） | 同时服务画质、CPU 与 AI grounding |
| P1-3 | **窗口级后台通道（方案 C MVP）**：协议新增 `CaptureWindow{ hwnd }` / `InputWindow{ hwnd, msg, x, y }`；被控端实现 WGC `CreateForWindow` + `PrintWindow` 降级 + `PostMessage`/UIA 注入；AI 工具新增 `rb_list_windows` / `rb_window_screenshot` / `rb_window_click` | 新通道独立于现有 screen/input，**默认不启用**；不改动现有链路 |
| P1-4 | **会话变更感知**：注册 `WTSRegisterSessionNotification`（`WM_WTSSESSION_CHANGE`），在登录/注销/锁屏/解锁/RDP 接管时重建采集与注入线程；`active_session_id` 增加「RDP 会话」分支 | 解决 R-S3 与「切换用户后托盘留在旧会话」 |
| P1-5 | **输入管线增强**：MouseMove 合并（同一帧内只保留最后一点）、相对模式、触摸注入（`SendInput` `TOUCH`）按需灰度 | 降延迟、扩场景；需主控端配合 |
| P1-6 | **winlogon 令牌路径降级为可选**：默认走「SYSTEM + journal playback → 用户令牌 + UIAccess」，winlogon 令牌只在显式开关下启用；增加 EDR 兼容性说明 | 降低 R-S1 的安全与合规风险 |
| P1-7 | **虚拟屏驱动治理**：明确获取方式与许可结论；Win11 24H2/25H2 签名策略验证；`USB\VID_*` 判定改为查 PnP 能力/驱动 INF 名 | R-V1/V7 |

### P2（产品级，需要商业决策）

| 编号 | 建议 | 说明 |
|---|---|---|
| P2-1 | **独立工作区（方案 D/E）**：面向企业版提供「Windows Server/AVD/VM 内的工作桌面」，Rebleach 只做信令与媒体通道 | 真正并行；需许可与运维方案 |
| P2-2 | **硬件编码矩阵**：NVIDIA NVENC / AMD AMF / Intel QSV / MF 统一抽象 + 能力探测 | 1080p60 与 4K 场景必需 |
| P2-3 | **AI 沙箱化执行**：`rb_exec` 默认在受限账户/Job Object/AppContainer 中运行，防提权与横向 | 主线三的安全底座 |
| P2-4 | **可观测性**：把后端命中率、DDA 重建次数、注入失败码、前台扰动检测做成指标上报管理端 | 让「降级/失效」从日志问题变成可监控问题 |

---

## 5. 验证方案

### 5.1 环境矩阵（全部为 **必须 Windows 10/11 真机**）

| 维度 | 取值 |
|---|---|
| 系统 | Win10 22H2(19045)、Win11 23H2(22631)、Win11 24H2(26100) |
| GPU | NVIDIA 独显、AMD 独显、Intel 核显（至少各 1 台） |
| 显示 | 单物理屏；双物理屏；物理 + 1~2 块 usbmmidd；混合 DPI 100%/125%/150%；负坐标布局 |
| 会话 | 已登录解锁、锁屏、UAC 提权弹窗、切换用户、RDP 连接/断开、休眠唤醒、显示器热插拔 |
| 网络 | 局域网直连、TURN 中继、限速 1Mbps/丢包 3% |

### 5.2 用例与判定标准

| ID | 用例 | 判定标准 | 真机 |
|---|---|---|---|
| T1 | 每屏 × 每 GPU 的 WGC `CreateForMonitor` | 记录返回码；成功则出帧、无边框、可关光标；失败归类 | ✅ |
| T2 | DDA 在 usbmmidd 上的出帧 | 静止 10s 内至少 1 帧；运动画面 ≥25fps；无 `ACCESS_LOST` 风暴 | ✅ |
| T3 | 锁屏/UAC 采集 | SYSTEM 托盘可出真实锁屏画面；用户托盘黑屏但不崩；解锁后 3s 内恢复 | ✅ |
| T4 | 锁屏注入与解锁 | 密码正确解锁成功率 ≥99%；错误密码有明确日志；解锁后首条键鼠不丢 | ✅ |
| T5 | 注入精度 | 四角+中心，误差 ≤1px；混合 DPI、跨屏负坐标同样达标 | ✅ |
| T6 | 前台扰动（**新验收项**） | 注入期间 `GetForegroundWindow()` / `GetCursorPos()` 不变、用户本地按键不被吞（方案 C）；现状 SendInput 模式下应记录「必然扰动」 | ✅ |
| T7 | 降级不可逆（R-C2） | 连续 3 次锁屏/解锁后仍为 DDA；否则判定 P0-2 未修好 | ✅ |
| T8 | 窗口级后台控制（P1-3） | 对 Notepad/Edge/Explorer/VS Code/UWP 计算器：被遮挡时可截、可点击、不抢焦点；管理员程序给出明确「不支持」 | ✅ |
| T9 | 会话切换 | 切换用户/RDP 接管后 5s 内新会话上线；旧会话资源释放 | ✅ |
| T10 | 服务/托盘竞态 | 杀托盘 5s 内重建；杀服务后托盘独立存活；双开只留一个；升级覆盖不残留 | ✅ |
| T11 | 虚拟屏 | 1~4 块增删、排布紧贴、分辨率如实、卸载无残留设备 | ✅ |
| T12 | 性能 | 1080p30：转换 ≤4ms、编码 ≤12ms、端到端 ≤120ms(LAN)、CPU ≤25%(8 核)、GPU 回读 ≤4ms；1440p30 可接受降级 | ✅ |
| T13 | 长稳 | 8h 连续会话无内存增长、无后端退化、无 PID 文件抖动 | ✅ |
| T14 | 安全 | 标准用户不可改配置/日志；证书仅在预期存储；日志无明文口令 | ✅ |

### 5.3 可在 Linux 沙箱完成的部分

- `cargo check --no-default-features`（非 Windows 目标）保证平台中立层未被破坏；
- 平台边界检查：`server/` 与 `client/` 非 Windows 模块不得出现 `windows::` / `Win32` 符号；`controller` 与 `agent` 互不引用；
- 单元测试：`target_size`、`split_annexb`、`bgra_to_i420`、坐标映射、`FrameCache::map_point`（已有，`video.rs:1321+`、`vision.rs:291+`）；
- 为 P0-4 增加「坐标映射表驱动测试」（虚拟桌面原点 + 缩放 + 负坐标），无需真机即可回归。

---

## 6. 影响面与风险

### 6.1 改动边界（必须遵守）

| 约束 | 现状 | 建议改动是否越界 |
|---|---|---|
| Windows 专属实现不得渗入 `server/` 与平台中立层 | 采集/注入/桌面均在 `client/src/*` 的 `#[cfg(windows)]` 或 client 内 | P1-3 新增窗口通道须放在 `capture/windows.rs` + `control.rs` 的 cfg 块内，协议只在 `protocol.rs` 加字段（server 端副本同步） |
| `controller` 与 `agent` feature 不可互引 | 当前 `ai/` 只在 controller，`child/service/virtual_display` 只在 agent | P1-3 的窗口通道属于 agent 侧能力，controller 只发消息 |
| 协议双端同步 | `client/src/protocol.rs` 与 `server/src/main.rs` 各一份 | 任何新 `ControlMsg` 必须同步两份，并考虑旧主控端兼容（未知消息应忽略） |

### 6.2 风险登记

| 类别 | 风险 | 缓解 |
|---|---|---|
| 功能回归 | 恢复 WGC 后在某些机器上启动变慢/黑屏 | 开关默认关；失败快速回退；记录每屏返回码 |
| 性能 | 引入硬件编码后画质/延迟波动 | 分档开关（软编/硬编）；保留 openh264 兜底 |
| 安全 | 窗口级注入被滥用为提权通道 | 仅允许同 IL/降 IL 目标；提权窗口显式拒绝；审批与审计 |
| 安全 | 令牌复制、证书信任、目录 ACL | P0-5 + P1-6；渗透测试 |
| 兼容性 | 第三方应用忽略 PostMessage/UIA | 明确支持矩阵；失败回退「激活 + SendInput」并提示用户 |
| 合规 | usbmmidd 再分发许可、Windows 客户端单会话/EULA | 法务确认；企业版改为 Server/AVD |
| 专利 | 虚拟屏 + 输入重定向 + 会话隔离组合 | 立项前 FTO；方案 C 优先，话术避免「隐私屏/多用户并行」类表述 |
| 运维 | 现场无法判断当前走的是哪个后端 | P2-4 指标 + 日志字段（backend、dda_rebuilds、inject_fail_code） |

### 6.3 回滚设计

- 所有新后端/新通道都由**环境变量或注册表开关**控制（例如 `REBLEACH_CAPTURE_ORDER=wgc,dda,gdi`），默认值与当前行为一致；
- 协议新增消息保持**可选**，旧端收到未知消息忽略（现有 `ControlMsg::from_json` 已是容错解析）；
- 安装包脚本改动（证书存储、ACL）保留旧分支，用 NSIS 条件跳转，可在不卸载的情况下回退；
- 任何 P1 项失败都不应阻断「DDA → GDI」主链路。

---

## 7. 附录

### 7.1 关键代码索引

| 主题 | 位置 |
|---|---|
| 采集后端选择 / 跳过 WGC | `client/src/capture/windows.rs:220-300` |
| WGC 实现（未调用） | `client/src/capture/windows.rs:398-518` |
| DDA 线程与重建 | `client/src/capture/windows.rs:795-947` |
| GPU 缩放 + 回读 | `client/src/capture/windows.rs:1102-1154` |
| 安全桌面采集兜底 | `client/src/capture/windows.rs:588-614`；`client/src/desktop.rs:194-213` |
| 编码参数 | `client/src/video.rs:763-777` |
| 码率自适应 / 背压 | `client/src/video.rs:1029-1062`、`:609-621` |
| 输入线程与桌面附着 | `client/src/control.rs:84-191`；`client/src/desktop.rs:228-326` |
| 坐标映射 | `client/src/control.rs:251-261` |
| 解锁流程 | `client/src/control.rs:749-903` |
| 会话派生优先级 | `app/src-tauri/src/child.rs:849-983` |
| 服务/会话监控 | `app/src-tauri/src/service.rs:121-188` |
| 会话锁定判断 | `app/src-tauri/src/agent.rs:547-567` |
| 虚拟屏增删/排布 | `app/src-tauri/src/virtual_display.rs:366-414`、`:440-577` |
| 安装钩子 | `app/src-tauri/nsis/agent-hooks.nsh:7-62` |
| AI 工具面 | `app/src-tauri/src/ai/tools.rs:60-388` |
| AI 截图/坐标 | `app/src-tauri/src/ai/vision.rs:178-237` |

### 7.2 外部依据（用于 §3.2 的事实核对）

- [IDXGIOutput1::DuplicateOutput](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput) —— `E_ACCESSDENIED` 与安全桌面需 LOCAL_SYSTEM
- [IDXGIOutputDuplication](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nn-dxgi1_2-idxgioutputduplication) —— 桌面切换/模式变化必须重建
- [Can a Windows service show the physical sign-in screen…](https://learn.microsoft.com/en-nz/answers/questions/6078579/can-a-windows-service-show-the-physical-sign-in-sc) —— 锁屏采集与令牌限制
- [SendInput doesn't work but it doesn't return an error](https://www.sysadmins.lv/retired-msft-blogs/alejacma/sendinput-doesnt-work-but-it-doesnt-return-an-error.aspx) —— 输入桌面 + `DESKTOP_JOURNALPLAYBACK`
- [Trials of Working on the WF Designer Test Team](https://learn.microsoft.com/en-gb/archive/blogs/tilovell/trials-of-working-on-the-wf-designer-test-team) —— 非输入桌面没有像素
- [GraphicsCaptureSession.IsBorderRequired](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession.isborderrequired) —— 去边框需用户同意
- [间接显示驱动程序模型概述](https://learn.microsoft.com/zh-cn/windows-hardware/drivers/display/indirect-display-driver-model-overview) —— IDD 定位
- [Windows 客户端单会话限制（Q&A）](https://learn.microsoft.com/en-gb/answers/questions/2192289/how-to-fix-my-rpd-when-i-try-to-run-rdp-i-get-your) —— RDP 会顶掉控制台
- [Remote Desktop Services 单会话策略](https://learn.microsoft.com/en-us/windows/client-management/mdm/policy-csp-admx-terminalserver) —— Server 多会话可配

### 7.3 术语

| 术语 | 含义 |
|---|---|
| DDA | Desktop Duplication API（`IDXGIOutputDuplication`） |
| WGC | Windows.Graphics.Capture（WinRT） |
| IDD | Indirect Display Driver（虚拟显示器） |
| 输入桌面 | 当前接收键鼠的桌面（Default / Winlogon / Screen-saver） |
| UIAccess | 清单要求 + 签名 + 安全路径授予的特权，可跨完整性级别操作 UI |
| UIPI | 用户界面特权隔离，阻止低 IL 进程向高 IL 窗口发消息/注入 |

---

*本报告为只读评估产出：除本文件外未改动仓库任何内容。所有标注 🔶 的条目需在 Windows 10/11 真机（含至少 1 台 Win10、1 台 Win11 24H2、独显与核显各一）验证后再定稿。*
