# Phase 2 · Windows 验证清单与已知风险（单仓库 integ/phase2）

- 目标提交：`origin/integ/phase2` @ `2380ade319c956cf36d70c7b35b999d0f09dc8ce`
  - 基线：`feat/viewer-recorder` @ `2f6a66a`；`client/` 相对 `2f6a66a` **零改动**
  - 服务器：从 `feat/web-viewer` 移植进同一仓库（`server/src/main.rs`、`server/web/viewer.html`、
    `server/web/mock-ws.mjs`、`server/web/check-viewer.mjs`、`docs/Phase2-WebViewer-协议.md`）
- 验证脚本：[Phase2-Windows-Verify.ps1](computer:///workspace/rebleach-core-pfcm646k/scripts/windows/Phase2-Windows-Verify.ps1)
- 审查方式：**只读代码审查** + 可离线执行的静态检查（临时 worktree，未修改分支代码）
- 结论标签：`[静态]` = 本次已实际执行/核对；`[Win]` = 必须在 Windows 10/11 + MSVC 真机执行
- **声明：本次仍未在 Windows 上构建或联调。** Linux 沙箱没有 C 编译器（`cc` 不存在），
  `cargo check` / `cargo test` 无法进行；已完成的是 `cargo metadata`、Node 页面契约检查、
  `cargo fmt` 全量解析与两端协议字段比对。

---

## 0. 结论摘要

1. `[静态]` **单仓库已闭环**：`server/web/viewer.html` 存在并由 `admin_page!(page_viewer, "../web/viewer.html")`
   → `include_str!` 编入二进制；`/viewer` 路由、`prepare_viewer`、`session_tickets`、RBF1 扇出都在
   `server/src/main.rs`；`client/src/webviewer.rs`、`client/src/rbf1.rs` 均在位。
2. `[静态]` **`Incoming.viewer` 两端一致**：server 与 client 都是
   `Incoming { from, peer_pubkey, #[serde(default)] viewer: bool }`；server 对票据 viewer 下发
   `viewer: true`，普通主控端下发 `viewer: false`。`ViewerControl / ViewerPayload / ViewerLeft`
   字段名两端一致；RBF1 头长 22、`kind <= 1`、单帧上限 256KiB（server `--ws-max-frame` 默认 262144）也一致。
3. `[静态]` `2f6a66a` 已修掉上一版清单中的 R1/R2/R3/R8：
   - 采集管线**互斥**：`viewer_pipeline_allowed` / `should_resume_web_push`，主控端优先；
     viewer 被拒绝时通过 `viewer_payload` 的 `log` 告知页面，主控端全部断开后自动恢复推流；
   - viewer 音频改为独立线程打开（不再阻塞信令循环，最长 3s 的 WASAPI 等待不再卡心跳）；
   - WASAPI 共享模式回退补上 `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`；
   - 显式 `RBLEACH_AUDIO_SOURCE=system` 失败时不再静默回退麦克风，而是报错并提示显式设 `mic`/`off`；
   - recorder 的 Ctrl+C 路径改为“先 abort 会话 → `session_end()` 封段 → `finish()`”，并新增单测
     `session_end_then_finish_finalizes_containers` 校验 moov 与 WAV 头回填。
4. `[静态]` 新的行为约束：**主控端在线时 viewer/recorder 会被明确拒绝**（不是并发共享）。
   这是为避开“两套采集+两个自愈看门狗+互踩 `USER_MAX_WIDTH`”的取舍，验收用例需按此预期编写。
5. `[静态]` 录制容器的收尾仍只在优雅退出时完成：**硬杀进程依旧会损坏 WAV 头 / 缺失 MP4 moov**，
   recorder 的 Ctrl+C 加固不能替代运维层面的优雅停止。

---

## 1. 静态检查结果（本次实际执行）

| 检查 | 命令 | 结果 |
|---|---|---|
| 工作区解析 | `cargo metadata --no-deps --offline` | exit 0（workspace、`server/Cargo.toml` 新依赖 `sha2`、dev-deps 调整均可解析） |
| viewer 页面契约 | `node server/web/check-viewer.mjs server/web/viewer.html` | `OK: 1 个内联脚本 + worklet 语法通过，14/14 项契约断言通过` |
| mock 信令脚本 | `node --check server/web/mock-ws.mjs` | exit 0 |
| 全仓 Rust 语法解析 | `cargo fmt --all -- --check` | rustfmt 1.9.0 解析全部通过；仅格式漂移（378 处 Diff，未修改代码） |
| 两端字段比对 | 脚本化提取 `Incoming/ViewerControl/ViewerPayload/ViewerLeft` | 字段列表完全一致 |
| RBF1 常量 | `client/src/rbf1.rs` vs `server/src/main.rs` | 头长 22 = `MEDIA_HEADER_LEN`；`kind<=1`；256KiB vs `--ws-max-frame` 262144 |
| 编译/单测 | `cargo check` / `cargo test` | **无法执行**：沙箱无 `cc`，build script 链接失败（与上一轮一致） |

> 未执行：任何 Windows 目标构建、`cargo test`、server/agent/recorder/浏览器联调、ffprobe。

---

## 2. 单仓库预检（脚本 `-Stage preflight`，`[静态]` 逻辑已按此实现）

脚本默认只用 `-RepoRoot`（单仓库）；`-ServerRepoRoot` 仅作为外部 server 检出的可选覆盖。

| 检查项 | 判据 |
|---|---|
| `server/web/viewer.html` | 文件存在 |
| `/viewer` 路由 | `server/src/main.rs` 匹配 `.route("/viewer", get(` |
| 页面编入二进制 | 匹配 `admin_page!(page_viewer, "../web/viewer.html")` |
| 票据/扇出 | 含 `prepare_viewer`、`session_tickets`、`viewer_joined`、`MEDIA_HEADER_LEN: usize = 22` |
| `client/src/webviewer.rs` | 文件存在（且 `client/src/rbf1.rs`、`protocol.rs` 存在） |
| 协议文档 | `docs/Phase2-WebViewer-协议.md` 存在 |
| `Incoming.viewer` | 两端都匹配 `Incoming { ... viewer: bool }` 且都带 `#[serde(default)]`；server 存在 `viewer: true` |
| `Viewer*` 消息 | `ViewerControl` / `ViewerPayload` / `ViewerLeft` 两端都存在 |
| RBF1 常量 | 头长 22 一致；`kind` 0/1 一致；256KiB 与 `ws_max_frame` 默认一致 |
| 上行白名单 | client `viewer_allows` 只放行 Hello/Ping/MediaFeedback/RequestKeyframe |

---

## 3. 必须在 Windows 真机执行的清单（`[Win]`）

| ID | 项目 | 操作 / 命令 | 通过判据 |
|---|---|---|---|
| W0 | 单仓库预检 | `.\Phase2-Windows-Verify.ps1 -Stage preflight -RepoRoot <repo>` | 契约项全 PASS；HEAD 匹配 `2380ade`（或明确记录差异） |
| W1 | 工具链 | `rustup target add x86_64-pc-windows-msvc`；VS Build Tools（C++）+ Windows SDK 10.0.26100+；`link.exe` | 预检 PASS；`cargo check` 不因链接器失败 |
| W2 | desktop check | `cargo check -p rebleach-client --features desktop --target x86_64-pc-windows-msvc` | exit=0，`audio_loopback.rs`/`webviewer.rs`/`capture/windows.rs` 零 error |
| W3 | 平台中立单测 | `cargo test -p rebleach-client --no-default-features --lib` | 0 failed（含新增 `session_end_then_finish_finalizes_containers`） |
| W4 | mock 端到端 | `cargo test -p rebleach-client --no-default-features --test viewer_ws_mock` | 1 test passed：RBF1 重组 + MP4 + WAV 头 |
| W5 | recorder 构建 | `cargo build --release -p rebleach-client --bin rebleach-recorder` | 生成 `target\release\rebleach-recorder.exe`；`--help` 正常 |
| W6 | **单仓库服务端** | `cargo build --release -p rebleach-server`；`target\release\rebleach-server.exe --addr 0.0.0.0:8088 --db ... --allow-insecure-defaults` | `/health`=200、`/viewer`=200；票据 API 返回 `mode/ws_url` |
| W7 | 被控端注册 | `rebleach-client.exe --server ws://127.0.0.1:8088/ws --id 200000001 --role controlled --fps 30` | `/api/v1/devices` 中 role=controlled、last_seen 新鲜 |
| W8 | 签票 | `POST /api/v1/sessions {device_id}` → `POST .../ticket {"mode":"record"\|"view"}` | 返回票据；重复使用 401；TTL=30s |
| W9 | 录制端联调 | `rebleach-recorder --server <ws_url> --target 200000001 --ticket <record票> --out <dir>` | `开始录制分段`；`rec-*.mp4` 增长；Ctrl+C 后打印 `录制汇总` |
| W10 | 浏览器 viewer | `http://127.0.0.1:8088/viewer?ticket=<view票>` | 出画面、可开声音；HUD 有 fps/kbps/RTT；record 模式不发 feedback |
| W11 | MP4 校验 | `ffprobe -show_streams -show_format -count_frames`；`ffmpeg -v error -i x.mp4 -f null NUL` | 仅 1 条 h264 视频轨、宽高偶数、帧数>0、解码零错误 |
| W12 | WAV 校验 | `ffprobe rec-*.wav` | `pcm_s16le / 48000 / 2ch`，时长>0.5s，与 MP4 差 ≤2s |
| W13 | Ogg 校验（可选） | `--features opus` 构建 + `opus.lib`/`opus.dll` | `.ogg`，`ffprobe` 显示 `opus/48000/2ch` |
| W14 | 音频降级 | `RBLEACH_AUDIO_SOURCE=off/system/mic` 各挂一次 record 票据 | `off`：无音频文件但 MP4 正常；`system` 失败时**报错而非静默回退**；`mic` 正常；三种都不断视频 |
| W15 | 无音频设备/服务会话 | Session 0 或禁用全部输出设备 | 不崩溃；页面收到 `log` 提示；仅视频 |
| W16 | **管线互斥** | WebRTC 主控端在线时开 viewer；再断开主控端 | 有主控端：viewer 被拒绝且页面显示“采集管线同一时刻只允许一条”；主控端断开后自动恢复推流（日志 `恢复 RBF1 推流`）；全程无 `🩺 自愈` 抖动 |
| W17 | 大关键帧分片 | server `--ws-max-frame 65536` 后重跑 4K/高码率 | viewer 可解码；recorder 重组字节一致 |
| W18 | 断线/重连 | 录制中 kill agent 或断网 | recorder 收尾当前段并 `Ended`；重新签票可继续；旧文件可解析 |
| W19 | 分辨率切换 | 录制中改分辨率/切屏 | 触发 `param-change` 新段，新段 `avcC` 与码流一致 |
| W20 | Tauri agent 对齐 | `cargo tauri build --no-default-features --features agent` | 与 CLI 被控端行为一致（脚本默认只覆盖 CLI） |
| W21 | 服务端自测（可选） | `cargo test -p rebleach-server` | 通过；覆盖票据一次性/过期、viewer_joined、RBF1 扇出、白名单 |

---

## 4. 已知风险

| 编号 | 等级 | 状态 | 位置 | 说明 / 建议 |
|---|---|---|---|---|
| R1 | 高 | **已修复（2f6a66a）** | `session.rs` 的 `viewer_pipeline_allowed` / `should_resume_web_push` | 改为互斥：主控端优先，viewer 拒绝并收到 `log` 提示；主控端全断后自动恢复。仍建议真机确认恢复时机与重签票流程（见 R14）。 |
| R2 | 高 | **已修复（2f6a66a）** | `audio_loopback.rs` 回退 `Initialize` | 已加 `AUTOCONVERTPCM \| SRC_DEFAULT_QUALITY`；24bit 混音设备的回退路径需真机验证确实不再 `AUDCLNT_E_UNSUPPORTED_FORMAT`。 |
| R3 | 中 | **已修复（2f6a66a）** | `webviewer.rs` | 音频在独立 `rbf1-audio` 线程打开，`ViewerPush::stop()` 通过 `audio_stop` 通知退出。 |
| R4 | 中 | **部分修复** | `bin/recorder.rs`、`recorder.rs` | Ctrl+C 改为 abort→`session_end()`→`finish()` 并新增单测；**硬杀/断电仍会留下坏文件**。运维必须优雅停止。 |
| R5 | 中 | 未变 | `recorder.rs` 帧时长 | 相邻 `ts_ms` 差值钳到 1..1000ms；跳帧 >1s 会压缩 MP4 时间轴，影响 W12 的 ≤2s 判据。 |
| R6 | 中 | **已解决** | 仓库结构 | server 已进同仓，不再需要 `feat/web-viewer` 检出；`-ServerRepoRoot` 仅作覆盖。 |
| R7 | 中 | 未变 | `server/web/viewer.html` | 非安全上下文/无 VideoDecoder 时拒绝连接；必须 localhost 或 HTTPS；票据一次性不能“先试后用”。 |
| R8 | 中 | **已修复（2f6a66a）** | `audio.rs` `source_explicit` | 显式指定 `system` 失败直接报错，不再静默切麦克风；页面收到 `log`。注意 `npm`/未设置环境变量时仍会回退麦克风（默认行为）。 |
| R9 | 低 | 未变 | `protocol.rs` `viewer_allows` + server 下行白名单 | 新增 viewer 控制消息必须两端同时改；record 模式禁 `media_feedback`。 |
| R10 | 低 | 未变 | RBF1 `ts_ms` | 进程内单调毫秒并截断为 u32；跨 agent 重启/超长会话需注意时间戳回跳。 |
| R11 | 低 | 未变 | 采集后端 | `REBLEACH_CAPTURE_ORDER=wgc,dda,gdi`、`REBLEACH_CAPTURE_FMT=bgra` 用于真机排查；脚本未自动覆盖。 |
| R12 | 低 | 未变 | 构建 | `openh264-sys2`/`rusqlite bundled` 需要 MSVC 链接器；只装 rust target 会在 check 阶段失败。 |
| R13 | 低 | 未变 | loopback 缓冲 | 200ms 缓冲 + 10ms 轮询；RBF1 音频突发到达，音画同步无机制（MP4 与 WAV/Ogg 本就分离），需实测延迟。 |
| R14 | 中 | **新增** | 互斥策略 | “主控端在线 → viewer 拒绝”是产品行为变化：并发观看/录制不再支持。若后续要求并发，需要把采集管线做成引用计数单例（而不是回退到双管线）。验收用例须明确此预期。 |
| R15 | 低 | **新增** | 两份协议副本 | 单仓库后 `client/src/protocol.rs` 与 `server/src/main.rs` 仍各有一份消息定义，靠手工同步；预检只覆盖 `Incoming/ViewerControl/ViewerPayload/ViewerLeft` 与 RBF1 常量，新增字段需扩展检查。 |
| R16 | 低 | **新增** | `-ServerRepoRoot` 覆盖 | 脚本默认按单仓库假设：client 文件始终从 `-RepoRoot` 读取，覆盖只影响 server 源码检查与 server 路径；跨仓库组合需人工确认 `client/` 版本。 |

---

## 5. 未验证 / 不能声称的部分

- 未在 Windows 上运行 `cargo check`、`cargo test`、`cargo build`；未启动 server/agent/recorder/浏览器。
- 未验证 WGC/DDA/GDI 三级降级、GPU 下采样、NV12 直出、分辨率切换（`capture/windows.rs` 仅调用点级审查）。
- 未验证 Tauri agent（服务/托盘/Session 0）路径；脚本默认用 `rebleach-client --role controlled` 代替。
- 未验证 `opus` 链接（缺 `opus.lib`/`opus.dll`）与 Ogg 播放兼容性。
- 未验证 UIAccess、NSIS、虚拟屏（与本 Phase 无关）。
- `cargo fmt --all -- --check` 有 378 处格式差异（仅格式，非语法错误），本次按要求未改分支代码。

## 6. 交付物与运行方式

- 验证脚本：[Phase2-Windows-Verify.ps1](computer:///workspace/rebleach-core-pfcm646k/scripts/windows/Phase2-Windows-Verify.ps1)
- 本清单：[Phase2-Windows-Checklist.md](computer:///workspace/rebleach-core-pfcm646k/scripts/windows/Phase2-Windows-Checklist.md)

```powershell
# 单仓库默认：预检（含 viewer 契约）+ 编译 + 单测 + 构建（client/recorder/server）
.\Phase2-Windows-Verify.ps1 -Stage preflight,check,test,build -RepoRoot D:\src\rebleach-core

# 真机联调：脚本用同仓 server/agent/recorder 跑全链路
.\Phase2-Windows-Verify.ps1 -Stage e2e -RepoRoot D:\src\rebleach-core `
    -AgentId 200000001 -LaunchRecorder -OpenViewer

# 音频降级 + 产物校验
.\Phase2-Windows-Verify.ps1 -Stage audio,probe -RepoRoot D:\src\rebleach-core -AgentId 200000001
```

- 脚本日志：`<repo>\target\phase2-logs\`（cargo 输出、server/agent/recorder 重定向日志、可选 zip）
- 录制产物：`<repo>\recordings\`（`rec-*.mp4`、`rec-*.wav|.ogg`、`audit.jsonl`）
- 真机日志：agent `%ProgramData%\Rebleach\rebleach.log`、`panic.log`；
  主控端 `%APPDATA%\rebleach-controller\controller.log`；CLI 身份 `%APPDATA%\rebleach\identity.json`
