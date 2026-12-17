# Phase 0 · 座位隔离（seat isolation）可证伪 PoC 报告

> 分支：`poc/seat-isolation`（基于 `trae/agent-9a3f9abdbd26acc8`）
> 代码：`app/src-tauri/src/seat_isolation.rs`（新增）+ `main.rs` 的 CLI 入口
> 状态：**代码已完成并通过 Windows MSVC 目标类型检查；运行结论必须在 Windows 10/11 真机产生**
> 本文中的 PASS/FAIL 都是「预期」，以真机跑出的 `STEP=` 行为准。

---

## 1. 要证伪的命题

Phase 0 的核心假设有三条，任意一条被推翻，方案就要换：

| 编号 | 命题 | 被推翻意味着 |
|---|---|---|
| H1 | 私有 desktop（`CreateDesktop`）可以承载真实应用（记事本）并完成键盘输入 | 独立桌面对真实应用无意义，只能自绘 |
| H2 | 在不切换输入桌面的前提下，`PostMessage`/UIA 能把输入送进私有桌面上的应用 | 只剩虚拟屏或 RDP seat 两条路 |
| H3 | `SendInput` 只在「调用线程所在桌面 == 输入桌面」时有效 | 一旦成立，说明 SendInput 仍是可靠兜底；一旦不成立，需重新评估注入栈 |

PoC 的设计原则是**每条结论都有可复现的现场证据**：不是"看起来能用"，而是
「消息计数器 + 控件文本回读 + 前台窗口句柄 + 光标坐标」四组数据同时成立。

---

## 2. 代码路径与实现要点

### 2.1 文件与入口

| 项 | 内容 |
|---|---|
| 新文件 | `app/src-tauri/src/seat_isolation.rs`（926 行，`#![cfg(windows)]`） |
| 模块声明 | `main.rs`：`#[cfg(all(feature = "agent", windows))] mod seat_isolation;` |
| CLI 入口 | `main.rs`：`--seat-isolation-poc`（在托盘/服务分发之前拦截，跑完即退出） |
| 新增 feature | `app/src-tauri/Cargo.toml` 的 `windows` 依赖增加 `Win32_System_StationsAndDesktops`（其余全部复用已有 feature） |
| 未改动 | `ai/`、`server/`、`client/src/protocol.rs`、以及前两个 PoC（`background_window.rs`/`child_session.rs`） |

### 2.2 场景与步骤编号

| STEP | 做什么 | 判定依据 |
|---|---|---|
| S1 | 记录 OS/SKU/build、是否提权、session id、是否 RDP、显示器数、当前桌面名、输入桌面名、前台窗口、光标 | 基线数据，供后面比对 |
| S2 | 新线程 `CreateDesktopW` → `SetThreadDesktop` → 注册窗口类 → 创建测试窗口 → 进入消息循环；**并在该线程上先调用一次 `SendInput`** | `desktop=… tid=… hwnd=…`；失败时记录 `CreateDesktopW` 的错误 |
| S3 | 以 `STARTUPINFO.lpDesktop = "winsta0\\RebleachSeatPoc"` 启动 `notepad.exe` | 回调 `CreateProcessW` 的错误原文 |
| S4a | 向测试窗口 `PostMessage(WM_MOUSEMOVE/WM_LBUTTONDOWN/WM_LBUTTONUP)` + 4 个 `WM_CHAR` | 窗口内 `WM_LBUTTONDOWN`/`WM_CHAR` 计数器 ≥1/≥4 |
| S4b | 找到 notepad 的 `Edit` 子控件，`PostMessage(WM_CHAR)` 写入 `seatpoc`，再 `WM_GETTEXT` 回读 | 回读文本包含 `seatpoc` |
| S5a | 比对注入前后的 `GetForegroundWindow` / `GetCursorPos` | 两者都必须**完全未变** |
| S5b | 读 S2 那次 `SendInput` 的返回值与 `GetLastError` | `ret==0` → 「非输入桌面不可用」成立（预期 PASS） |
| S6 | UIA：`ElementFromHandle(edit)` → `ValuePattern.SetValue("seat-uia")` → 回读 | 回读包含 `seat-uia` |
| S7 | 可选（`--unsafe-switch-desktop`）：切到私有桌面 → 再 `SendInput` → 立即切回 | `ret>0` 且点击计数增长 → 证明「SendInput 依赖输入桌面」 |
| S8 | 结束 notepad、`PostThreadMessage(WM_QUIT)`、关闭 desktop 句柄 | 日志 `清理完成` |

### 2.3 为什么这样设计

- **独立线程**：`SetThreadDesktop` 在已创建窗口或安装过 hook 的线程上会失败，
  所以桌面切换、窗口创建、消息循环都必须在新线程内完成。
- **自建测试窗口**：只有自己写的 WndProc 才能**精确**回答"消息到没到"；
  记事本只用来验证"真实应用"路径（它的 Edit 控件可以通过 `WM_GETTEXT` 回读）。
- **默认不碰用户桌面**：`SendInput` 只在私有桌面线程里调用，**绝不**从主线程向当前前台注入，
  避免 PoC 误点用户正在用的窗口。想验证"输入桌面上 SendInput 可用"必须显式加
  `--unsafe-switch-desktop`，它会真实切换控制台画面。
- **可回滚**：S7 先 `OpenInputDesktop` 保存原桌面句柄，实验后立即 `SwitchDesktop` 切回；
  即便中途失败，`Ctrl+Alt+Del` → 取消也能回到默认桌面。

---

## 3. 运行步骤

### 3.1 构建

```powershell
# 被控端构建（agent feature）
cargo tauri build --no-default-features --features agent --config src-tauri/tauri.agent.conf.json
# 或仅编译验证
cargo build --release -p rebleach-app --no-default-features --features agent
```

### 3.2 运行

```powershell
# 基础场景（安全，不切换桌面、不点用户窗口）
rebleach.exe --seat-isolation-poc

# 对照实验（会真实切换控制台桌面约 1 秒）
rebleach.exe --seat-isolation-poc --unsafe-switch-desktop
```

> 输出位置：release 为 GUI 子系统、无控制台，**结论看日志**：
> `%ProgramData%\Rebleach\rebleach.log`（搜 `[seat]`）。
> 若日志没有内容，通常是 ProgramData\Rebleach 由 SYSTEM 创建、普通用户无写权限，
> 请用管理员运行，或先 `icacls` 放开写权限。

### 3.3 采集结果

```powershell
Select-String -Path "$env:ProgramData\Rebleach\rebleach.log" -Pattern '\[seat\]' |
  Select-Object -Last 40 | ForEach-Object { $_.Line }
```

把 `STEP=S4a/S4b/S5a/S5b/S6/S7` 六行贴回即可判定，无需人工观察界面。

---

## 4. 预期结果与判读

### 4.1 预期（待真机确认）

| 场景 | S4a PostMessage | S4b 记事本 | S5b SendInput | S6 UIA |
|---|---|---|---|---|
| Win10/11 Pro，普通用户，私有桌面 | PASS | PASS（记事本为经典 Win32） | FAIL(ret=0) | PASS 或 FAIL |
| 同上，管理员运行 | PASS | PASS | FAIL(ret=0) | PASS |
| 私有桌面 + 记事本被换为 Store 版（Win11 24H2 部分机型） | PASS | UNKNOWN/FAIL | FAIL | — |
| RDP 会话内 | PASS | PASS | FAIL | 可能 FAIL（UIA 跨会话受限） |

**关键预期**：S5a 必须 PASS（前台窗口与光标完全不动）。若 S5a 出现 FAIL，
说明我们的注入路径意外触发了前台切换，方案即判定不可行。

### 4.2 判读表

| 观测 | 结论 |
|---|---|
| S4a PASS + S5a PASS | 私有桌面上"消息级注入"可行，**不抢前台**成立 |
| S4a PASS + S4b FAIL | 消息能到自绘窗口，但到不了真实应用 → 真实应用需要 UIA 或真实输入，需再验证 |
| S5b PASS（ret=0） | 证实 SendInput 不能在非输入桌面工作 → 任何"隐藏桌面 + SendInput"方案无效 |
| S5b FAIL（ret>0 且有点击） | 我们的前提错了，需重新评估（Windows 行为发生变化） |
| S7 PASS（切换后 ret>0） | 证实"要让 SendInput 生效必须切走用户桌面"→ 直接排除该路线 |
| S6 PASS | UIA 可跨桌面操作控件 → 这是最理想的自动注入路径（不依赖焦点/坐标） |
| S2 FAIL | `CreateDesktopW` 被策略/权限拦截（部分企业安全软件会拦）→ 该客户环境只能走虚拟屏或 RDP seat |

---

## 5. 失败回退：RDP seat

若 H2 被推翻（PostMessage/UIA 都进不去私有桌面），按以下顺序回退：

| 顺序 | 回退方案 | 说明 | 代价 |
|---|---|---|---|
| 1 | **同会话虚拟屏 + 窗口级控制（L1）** | 已有 PoC（`--bg-poc`）：`CreateForWindow` + `PostMessage`/UIA；不依赖私有桌面 | 应用需窗口化，最小化/DRM 场景无效 |
| 2 | **RDP seat（本次的正式回退）** | 让被控端以本机 RDP 回环方式开一个独立会话（`mstsc /v:localhost` 或 `/admin`），在该会话里跑被控端 agent，注入只作用于该会话桌面 | 需要 Pro/Enterprise（Home 无 RDP 主机）；需要账号密码或凭据委托；会话建立有 3~8s 开销；GPU 能力受限（WARP/RemoteFX 视策略） |
| 3 | **Windows Server / AVD 多会话** | 真正的多会话宿主，天然隔离 | 需要 Server/云主机，产品形态变化 |
| 4 | **独立虚拟机** | 隔离最强 | 成本最高，且"操作真实机器"的诉求不满足 |

**RDP seat 的关键验证点**（本轮不做，列入下一阶段）：
- 本机回环 RDP 是否允许同账号并发（Pro 默认策略会踢掉控制台会话，需要改 `fSingleSessionPerUser` 或使用不同账号）；
- 在 RDP 会话内 `WGC`/`DDA` 是否可用（DDA 在 RDP 会话通常不可用）；
- RDP 会话断连后会话是否保留（`tscon`/`qwinsta` 状态）。

---

## 6. 真机检查清单

每个格子都要跑一次 `--seat-isolation-poc` 并记录 S2~S7。

| # | 系统 | SKU | 权限 | 场景 | 关注点 |
|---|---|---|---|---|---|
| 1 | Win10 21H2 | Pro | 普通 | 默认桌面 | 基线 |
| 2 | Win10 21H2 | Pro | 管理员 | 默认桌面 | `CreateDesktop` 是否受策略影响 |
| 3 | Win11 23H2 | Pro | 普通 | 默认桌面 | 基线 |
| 4 | Win11 23H2 | Pro | 管理员 | 默认桌面 | 基线 |
| 5 | Win11 23H2 | Home | 普通 | 默认桌面 | 桌面/注入是否受限（预期与 Pro 相同） |
| 6 | Win10 22H2 | Enterprise | 管理员 | 默认桌面 | 企业策略/EDR 拦截 `CreateDesktop` |
| 7 | 任一 | 任一 | — | **锁屏**后运行 | 锁屏时能否创建/枚举桌面；恢复后行为 |
| 8 | 任一 | 任一 | — | **切换用户**后运行 | 进程在哪个会话、桌面名是否变化 |
| 9 | 任一 | 任一 | — | **RDP 会话内**运行 | UIA/PostMessage 跨会话表现 |
| 10 | 任一 | 任一 | — | 存在 usbmmidd 虚拟屏 | 显示器数变化是否影响（本 PoC 不做采集，仅记录） |
| 11 | 任一 | 任一 | — | `--unsafe-switch-desktop` | 切换是否成功、能否切回、耗时 |
| 12 | 任一 | 任一 | — | 记事本被替换为 Store 版 | S3/S4b 是否 UNKNOWN |

判定标准：把每个格子的 `S4a/S4b/S5a/S5b/S6/S7` 六项结果填表；只要有一格 S5a=FAIL，
该环境即判定"会抢前台"，方案不可用。

---

## 7. 已知限制与风险

| 项 | 说明 |
|---|---|
| 沙箱无法验证 | Linux 沙箱只能做类型检查（`cargo check --target x86_64-pc-windows-msvc`），**所有运行时结论必须真机产生** |
| 记事本 UWP 化 | Win11 24H2 起部分机型 `notepad.exe` 会重定向到 Store 版，无法在私有桌面上启动 → S3/S4b 记 UNKNOWN，不影响 S4a |
| UIPI | 低完整性进程给高完整性窗口 `PostMessage` 会被静默丢弃；本 PoC 目标是自己启动的进程，不受该限制，但产品化时必须处理 |
| `CreateDesktop` 被拦截 | 部分 EDR/组策略会拦截创建桌面；S2 失败即证明该客户环境不可用 |
| S7 的真实切换 | 会短暂把控制台切到空白桌面，远程操作时可能"看不到画面"；已默认关闭并提供"立即切回" |
| 会话 0 | 服务上下文没有交互桌面，本 PoC 必须在用户会话运行（与现有"服务派生到用户会话"架构一致） |
| 未覆盖 | 子会话（child session）不在本 PoC 内，见 `--child-session-poc`；虚拟屏驱动行为见第一轮报告 §2.6 |

---

## 8. 与 Phase 0 决策的关系

跑完真机后按结果二选一（或组合）：

- **S4a/S4b 至少一项 PASS 且 S5a PASS** → 私有桌面可承载"后台注入"，
  下一步做"窗口级 + 私有桌面"的混合原型（把 L1 的 `CreateForWindow` 放到私有桌面）。
- **S4 全 FAIL 或 S5a FAIL** → 放弃私有桌面路线，转 **RDP seat**（§5 方案 2），
  并在产品上明确"后台控制需要独立会话"。

无论哪种结果，`S5b` 与 `S7` 的数据都会沉淀为"为什么不用 SendInput"的技术依据，
避免后续重复讨论。
