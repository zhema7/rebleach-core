# Phase 2 · Windows 验证清单与已知风险

- 目标提交：`origin/feat/viewer-recorder` @ `870c6ea013f2f2f0378c5476c6ed1cee9342dc6e`
- 验证脚本：[Phase2-Windows-Verify.ps1](computer:///workspace/rebleach-core-pfcm646k/scripts/windows/Phase2-Windows-Verify.ps1)
- 审查方式：**只读代码审查**（在 `870c6ea` 的临时 worktree 中阅读，未修改分支代码）
- 结论标签：`[静态]` = 本次已完成的代码/绑定核对；`[Win]` = 必须在 Windows 10/11 + MSVC 真机执行
- **声明：本次没有在 Windows 上执行任何构建、单测或联调。** Linux 沙箱缺少 C 编译器（`cc` 不存在），
  连 `cargo check -p rebleach-client --no-default-features` 都在 `quote`/`libc` 的 build script 阶段失败，
  因此“平台中立的单测能在 Linux 跑”这一说法本次也未被实际验证。

---

## 0. 结论摘要

1. `[静态]` WASAPI loopback 用到的 `windows` 0.62 API（`IMMDeviceEnumerator` / `IAudioClient` /
   `IAudioCaptureClient` / `CoInitializeEx` / `CoTaskMemFree`）与本地 `windows-0.62.2` 绑定**逐签名一致**，
   Cargo feature（`Win32_Media_Audio`、`Win32_System_Com_StructuredStorage`、`Win32_System_Variant` 等）齐全。
2. `[静态]` RBF1 22 字节头、分片/重组、音频帧与录制端 MP4/WAV 封装与 `feat/web-viewer` 的
   `docs/Phase2-WebViewer-协议.md` §5/§6 一致；`viewer_ws_mock` 用本地 mock 覆盖了端到端字节一致性。
3. `[静态]` **阻塞项：`feat/viewer-recorder` 的 `server/src/main.rs` 没有任何票据 / viewer 实现**
   （`session_tickets`、`prepare_viewer`、RBF1 扇出都只存在于 `feat/web-viewer` @ `984f87c`）。
   真机联调必须使用 `feat/web-viewer` 构建的服务端，或使用已合并该分支的版本。
4. `[静态]` 三个 Windows 专属高风险点：Web 查看端会**再起一条采集/编码管线**（与 WebRTC 主控端并存时
   CPU 翻倍且两个自愈看门狗都可能重启 agent）；WASAPI 共享模式的 16bit PCM 回退**缺少
   `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`**，在 24bit 混音设备上大概率无效；录音端被强杀会留下
   未回填的 WAV 头 / 无 `moov` 的 MP4。
5. `[静态]` 降级链本身存在且不 panic：`system → mic → 仅视频`；viewer 路径会打印明确原因并继续推视频，
   但“系统声音不可用静默回退麦克风”会改变采集语义（隐私面），需要在真机上显式确认。

---

## 1. 静态审查结论（`[静态]`）

### 1.1 构建与 feature 边界

| 项 | 结论 |
|---|---|
| `rebleach-recorder` bin | 无 `required-features`，默认 feature（`desktop`）会连带编译 cpal/openh264/windows/winit；也可 `--no-default-features` 瘦构建（脚本会额外检查）。源码手写参数解析，不依赖 clap。 |
| `rbf1` / `recorder` | `client/src/lib.rs` 中**无条件**编译，因此 `--no-default-features --lib` 的测试覆盖分片、MP4、WAV/Ogg。 |
| `webviewer` / `audio_loopback` | 仅在 `feature = "desktop"` 下编译；`--no-default-features` **不会**覆盖它们，必须靠 `--features desktop --target ...` 的 check 覆盖。 |
| `audio` | `Pcm48Stereo` 走同一套 `EncoderState`，48k/2ch、20ms=960 帧×2 声道×2 字节=3840 字节，与 RBF1 头一致。 |
| `opus` / `hw-h264` | 默认关闭。`opus` 直接 `#[link(name = "opus")]`，Windows 需要 `opus.lib` 可被 `LIB` 找到 + 运行时 `opus.dll`；关闭时 `OpusEncoder::new` 返回错误，录制端自动落 WAV（不是 Ogg）。 |
| edition/MSRV | workspace 声明 `rust-version = "1.80"`，但 `edition = "2024"` 实际要求 rustc ≥ 1.85；脚本预检会把 < 1.85 判为失败。 |

### 1.2 `windows` 0.62 绑定核对（audio_loopback.rs）

已对照 `windows-0.62.2` 源码逐项确认（调用写法与绑定签名匹配）：

- `IMMDeviceEnumerator::GetDefaultAudioEndpoint(EDataFlow, ERole)`、`EnumAudioEndpoints(EDataFlow, DEVICE_STATE)`
- `IMMDevice::Activate::<IAudioClient>(CLSCTX, Option<*const PROPVARIANT>)`
- `IAudioClient::GetMixFormat() -> Result<*mut WAVEFORMATEX>`
- `IAudioClient::Initialize(AUDCLNT_SHAREMODE, u32, i64, i64, *const WAVEFORMATEX, Option<*const GUID>)`
- `IAudioClient::GetService::<IAudioCaptureClient>()`
- `IAudioCaptureClient::GetBuffer(*mut *mut u8, *mut u32, *mut u32, Option<*mut u64>, Option<*mut u64>)`
- `GetNextPacketSize` / `ReleaseBuffer(u32)`
- `CoInitializeEx(None, COINIT_MULTITHREADED) -> HRESULT` 与 `HRESULT::is_ok()`
- `CoTaskMemFree(Option<*const c_void>)`、`MMDeviceEnumerator` CLSID、`eRender` / `eConsole` 常量

未完成的静态核对：`capture/windows.rs` 有 600+ 行改动（WGC/DDA/GDI、D3D11 VideoProcessor、
`GraphicsCaptureItem` interop、NV12 回退）。本次只确认了后端顺序与 `REBLEACH_CAPTURE_FMT=bgra`
开关的读取路径，**没有逐签名核对全部 WinRT/D3D11 调用**，这部分必须靠真机 `cargo check` 兜底。

### 1.3 RBF1 / 录制契约

- 头布局 22 字节、大端 `seq/ts_ms/w/h`、`flags.bit0=key / bit1=more`，与协议文档 §6 一致。
- `fragment()` 按 `--ws-max-frame` 切片；`Assembler` 按 `kind` 分开累积，音频帧可插在视频分片之间不破坏重组。
- 录制端 MP4 **只含视频轨**（SPS/PPS 同时进 `avcC` 与码流），音频按 `stem` 独立成 `.wav`/`.ogg`，
  与 MP4 同名同段；`audit.jsonl` 记录 `recorder_start/segment_open/segment_close/recorder_stop`。
- `viewer_ws_mock` 断言：重组后的访问单元与发送端逐字节一致、mdat 内 NAL 序列一致、
  WAV 头为 `pcm_s16le / 48000 / 2ch`、data 长度=两帧之和。

### 1.4 音频降级链

`RBLEACH_AUDIO_SOURCE` = `system`（默认，Windows）→ loopback；失败回退 `cpal` 麦克风；
再失败则由会话侧记录 `音频启动失败（会话继续无音频）` / viewer 侧 `RBF1 音频不可用，仅推视频`。
`off` 直接返回明确错误，不 panic。

### 1.5 服务端与文档

- `feat/viewer-recorder` 的 `server/src/main.rs`（2539 行）里搜不到 `ticket` / `viewer` / `record`，
  只有 `model` 字段命中；`server/web/` 也没有 `viewer.html` / `mock-ws.mjs`。
- 代码注释引用的 `docs/Phase2-WebViewer-协议.md` **不在本分支**（本分支 `docs/` 只有使用说明与图片），
  文档只存在于 `feat/web-viewer`。
- 服务端设备 ID 校验为纯数字（`validate_device_id`），因此 `--id devB` 这类 ID 无法建会话/签票。

---

## 2. 必须在 Windows 真机执行的清单（`[Win]`）

> 执行顺序即编号顺序；每条给出判据。脚本对应阶段写在括号里。

| ID | 项目 | 操作 / 命令 | 通过判据 |
|---|---|---|---|
| W1 | 工具链 | `rustup target add x86_64-pc-windows-msvc`；确认 VS Build Tools（C++）+ Windows SDK 10.0.26100+；`link.exe` 可用 | `rustup target list --installed` 含 msvc；`cargo check` 不因链接器失败（stage: preflight） |
| W2 | desktop check | `cargo check -p rebleach-client --features desktop --target x86_64-pc-windows-msvc` | exit=0；重点看 `audio_loopback.rs`、`webviewer.rs`、`capture/windows.rs` 零 error（stage: check） |
| W3 | 平台中立单测 | `cargo test -p rebleach-client --no-default-features --lib` | 0 failed；覆盖 `rbf1`、`recorder`、`audio_codec`（stage: test） |
| W4 | mock 端到端 | `cargo test -p rebleach-client --no-default-features --test viewer_ws_mock` | 1 test passed：RBF1 重组 + MP4 + WAV 头（stage: test） |
| W5 | recorder 构建 | `cargo build --release -p rebleach-client --bin rebleach-recorder` | 生成 `target\release\rebleach-recorder.exe`；`--help` 正常；缺 `--target` 时报错退出（stage: build） |
| W6 | 服务端版本 | 用 `feat/web-viewer` @ `984f87c` 构建并启动 `rebleach-server --addr 0.0.0.0:8088 --db ... --allow-insecure-defaults` | `GET /health`=200、`GET /viewer`=200；日志出现票据表迁移（stage: e2e） |
| W7 | 被控端注册 | `rebleach-client.exe --server ws://127.0.0.1:8088/ws --id 200000001 --role controlled --fps 30` | 设备出现在 `/api/v1/devices`，role=controlled（stage: e2e） |
| W8 | 签票 | `POST /api/v1/sessions {device_id}` → `POST /api/v1/sessions/{id}/ticket {"mode":"record"}` / `{"mode":"view"}` | 返回 `ticket`、`mode`、`ws_url`；TTL=30s；同一票据第二次使用返回 401（stage: e2e） |
| W9 | 录制端联调 | `rebleach-recorder --server <ws_url> --target 200000001 --ticket <record票> --out <dir> --segment-secs 300` | 日志出现 `RBF1 推流`/`开始录制分段`；`rec-*.mp4` 增长；`Ctrl+C` 后打印 `录制汇总`（stage: e2e） |
| W10 | 浏览器 viewer | 打开 `http://127.0.0.1:8088/viewer?ticket=<view票>`（必须 localhost 或 https） | 页面显示会话/分辨率/FPS；canvas 出画面；点“开启声音”后有声音；record 模式下服务端不转发 `media_feedback` |
| W11 | MP4 校验 | `ffprobe -v error -show_streams -show_format -count_frames rec-*.mp4`；`ffmpeg -v error -i rec.mp4 -f null NUL` | 仅 1 条 video 流、`h264`、宽高偶数且 >0、`nb_read_frames>0`、解码零错误（stage: probe） |
| W12 | WAV 校验 | `ffprobe ... rec-*.wav` | `pcm_s16le`、48000 Hz、2 声道、duration>0.5s，且与 MP4 时长差 ≤2s（stage: probe） |
| W13 | Ogg 校验（可选） | 以 `--features opus` 构建 recorder，准备 `opus.lib`/`opus.dll` 后重跑 | 产物为 `.ogg`，`ffprobe` 显示 `opus/48000/2ch`（stage: probe + `-WithOpus`） |
| W14 | 音频降级 | 分别以 `RBLEACH_AUDIO_SOURCE=off/system/mic` 启动被控端，各挂一次 record 票据 | `off`：无 wav/ogg 但 MP4 正常；`system`：日志 `系统声音采集已启动`，失败则出现 `回退麦克风`；三种模式视频都不中断（stage: audio） |
| W15 | 无音频设备/服务会话 | 在 Session 0（服务）或禁用所有输出设备时启动 agent，再挂 viewer | 不崩溃；日志给出可读原因；仅视频可看（stage: audio，需人工构造） |
| W16 | 并发主控端 + viewer | WebRTC 主控端保持连接时再开 viewer，观察 CPU 与日志 | 记录是否出现两条采集线程（`启动屏幕采集` 两次）、是否触发 `🩺 出帧已中断` / `自愈` / 进程重启；CPU 不应翻倍到不可用（见风险 R1） |
| W17 | 大关键帧分片 | 服务端 `--ws-max-frame 65536`（默认 262144）后重跑 4K/高码率场景 | viewer 仍能解码；recorder 重组字节一致；服务端 `media_frames_*` 计数正常（stage: e2e） |
| W18 | 断线/重连 | 录制中 kill agent 或断网 | recorder 收尾当前段并 `Ended`；重新签票后可继续；不产生损坏文件（stage: e2e） |
| W19 | 分辨率切换 | 录制中改分辨率/切屏 | 触发 `param-change` 新段，新段 `avcC` 与码流一致，ffprobe 可解（stage: probe） |
| W20 | Tauri agent 对齐 | 用 `cargo tauri build --no-default-features --features agent` 构建并跑同一套 viewer 流程 | 与 CLI 被控端行为一致；服务/托盘场景下也能推 RBF1（当前脚本只覆盖 CLI） |

---

## 3. 已知风险

| 编号 | 等级 | 位置 | 现象 / 原因 | 影响与建议 |
|---|---|---|---|---|
| R1 | **高** | `webviewer.rs:67`、`video.rs:346-396` | `webviewer::spawn` 直接再调 `video::spawn_capture_supervisor`，而该函数**没有单例/共享**；文件头注释“共用同一条采集/编码管线”与实现不符。每个 supervisor 还各带一个自愈看门狗，连续 3 次自愈会 `restart_agent_process`。 | WebRTC 主控端 + Web viewer 同时在线 = 两条采集+编码线程（CPU/GPU 翻倍）、两个看门狗可能互相重启 agent；且 `USER_MAX_WIDTH` 被新管线重置，影响正在进行的 WebRTC 画质。真机必须实测 W16；中期建议做成引用计数的单例管线。 |
| R2 | **高** | `audio_loopback.rs:377-431` | 回退用自建 16bit `WAVEFORMATEX` 重新 `Initialize`，但没有 `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`。共享模式要求格式等于混音格式，否则 `AUDCLNT_E_UNSUPPORTED_FORMAT`。 | 设备混音格式为 24bit PCM 等未覆盖位深时，回退必然失败 → 直接掉到麦克风（语义/隐私变化）或无音频。建议加 `AUTOCONVERTPCM \| SRC_DEFAULT_QUALITY`，或在文档里明确“只支持 f32/i16/i32 混音格式”。 |
| R3 | 中 | `webviewer.rs:71-76` + `audio_loopback.rs:137-159` | viewer 接入时在信令 `select!` 循环里**同步**启动音频采集，loopback 打开最多等 3 秒。 | 首个 viewer 接入可能让 agent 信令循环卡住数秒（ping/心跳延迟、`viewer_control` 积压）。建议把 `start_capture_with` 放到 `spawn_blocking`。 |
| R4 | 中 | `recorder.rs:1332-1343`、`recorder.rs:839+` | WAV 头与 MP4 `moov` 只在 `finish()` 回填；`Ctrl+C` 才会走 `finish()`。 | 直接 `Stop-Process` / 断电/崩溃会得到 0 长度 WAV 与无法解析的 MP4。脚本因此只用新控制台 + 提示 Ctrl+C；运维需避免强杀。 |
| R5 | 中 | `recorder.rs:797-803` | 帧时长取相邻 `ts_ms` 差值并钳位到 1..1000ms。 | 编码端跳帧/卡顿 >1s 时，MP4 时长会被压缩，音视频时长差变大；W12 的 ≤2s 判据可能失败。属于“容器时间轴近似”，需要真机确认可接受。 |
| R6 | 中 | 分支依赖 | `feat/viewer-recorder` 的 server 无票据/viewer；协议文档也不在本分支。 | 直接用本分支 server 联调会 401/404，或被误判为客户端 bug。必须固定服务端为 `feat/web-viewer` @ `984f87c`，并注意后续合并时的字段漂移（`Incoming.viewer`、`viewer_joined`、`viewer_control`、`viewer_payload`）。 |
| R7 | 中 | 浏览器 viewer | `viewer.html` 在 `!isSecureContext`、无 `VideoDecoder`/`AudioWorklet` 时**拒绝连接**（票据一次性，不能先试后用）。 | 用 `http://<局域网IP>/viewer` 一定失败。必须 localhost 或 HTTPS 反代；Safari <16.4 / 旧 Firefox 也会被拒。 |
| R8 | 中 | `audio.rs:385-393` | 系统声音失败后回退麦克风，仅 `warn!` 一条日志，`source` 变为 Mic 但业务语义仍像“系统声音”。 | 用户以为在录系统声音，实际录到麦克风（隐私/合规风险）。建议 UI/审计显式标注实际音源；W14 要专门核对这条日志。 |
| R9 | 低 | `protocol.rs:406`、`webviewer.rs:204-247` | viewer 白名单只放行 hello/ping/media_feedback/request_keyframe；record 模式禁 feedback。 | 任何新增控制消息会被静默丢弃。做 computer-use 或画质调节时必须同步两端白名单，否则“消息发了但没效果”。 |
| R10 | 低 | RBF1 `ts_ms` | `now_ms()` 是**进程启动以来的毫秒**，`ViewerEvent` 再截断为 u32。 | agent 重启或录制超过 ~49 天会出现时间戳回跳/截断；单段录制内一般无感，跨进程续录需注意。 |
| R11 | 低 | 采集后端 | `REBLEACH_CAPTURE_ORDER=wgc,dda,gdi`，`REBLEACH_CAPTURE_FMT=bgra` 可强制回退。 | 真机排查黑屏时要分别验证 NV12 直出与 BGRA 回退两条路径；脚本未覆盖采集后端切换，需手工。 |
| R12 | 低 | 构建 | `openh264-sys2` 与多个 build script 需要 MSVC 链接器，`cargo check` 也不能只装 rust target。 | 只装 rustup target 会在 check 阶段失败；预检已包含 link.exe/vswhere 检查。 |
| R13 | 低 | `audio_loopback.rs:61-62` | loopback 的 `Initialize` 申请 200ms 缓冲，且按 10ms 轮询 `GetNextPacketSize`。 | RBF1 音频以 20ms 帧突发到达，端到端音频延迟可能到百毫秒级；MP4 与 WAV/Ogg 本就是独立文件，没有音视频同步机制，viewer 侧音画偏移需实测。 |

---

## 4. 未验证 / 不能声称的部分

- 未在 Windows 上运行 `cargo check`、两条 `cargo test`、`cargo build`；未启动 server/agent/recorder/浏览器。
- 未验证 WGC/DDA/GDI 三级降级、GPU 下采样、NV12 直出、分辨率切换（`capture/windows.rs` 仅做了调用点级审查）。
- 未验证 Tauri agent（服务/托盘/Session 0）路径；脚本默认用 `rebleach-client --role controlled` 代替。
- 未验证 `opus` 链接（缺 `opus.lib`/`opus.dll`）与 Ogg 产物的播放器兼容性。
- 未验证 UIAccess、NSIS、虚拟屏等与本 Phase 无关的项。

## 5. 交付物

- 验证脚本：[Phase2-Windows-Verify.ps1](computer:///workspace/rebleach-core-pfcm646k/scripts/windows/Phase2-Windows-Verify.ps1)
- 本清单：[Phase2-Windows-Checklist.md](computer:///workspace/rebleach-core-pfcm646k/scripts/windows/Phase2-Windows-Checklist.md)
- 脚本日志默认目录：`<repo>\target\phase2-logs\`（含 cargo 输出、agent/server/recorder 重定向日志、可选 zip）
- 录制产物默认目录：`<repo>\recordings\`（`rec-*.mp4`、`rec-*.wav|.ogg`、`audit.jsonl`）
- 真机日志位置：agent `%ProgramData%\Rebleach\rebleach.log`、崩溃 `panic.log`；
  主控端 `%APPDATA%\rebleach-controller\controller.log`；CLI 身份 `%APPDATA%\rebleach\identity.json`
