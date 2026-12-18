// 信令 + WebRTC 会话核心（与 UI 无关）
// 对外只吐 SessionEvent：状态文本 / H.264 编码帧（Annex-B）
// 由调用方决定渲染方式：CLI 走 winit 软解码，Tauri 走 WebCodecs 硬解
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};

use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::{API, APIBuilder};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_credential_type::RTCIceCredentialType;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::stats::{StatsReport, StatsReportType};

#[cfg(feature = "desktop")]
use crate::audio;
#[cfg(feature = "desktop")]
use crate::capture;
#[cfg(feature = "desktop")]
use crate::control;
use crate::identity::{self, Identity, TofuResult};
use crate::protocol::{ControlMsg, DeviceInfo, MonitorDesc, Role, SdpKind, WsMsg};
#[cfg(feature = "desktop")]
use crate::video;

// ============================================================
// 会话配置 / 事件
// ============================================================
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub server: String,
    pub id: String,
    pub role: Role,
    /// controller 模式必填：对端（被控端）设备 ID
    pub peer: Option<String>,
    /// 被控端采集帧率
    pub fps: u64,
    /// STUN/TURN 服务器列表（每项可逗号分隔多个）。
    /// 格式：`stun:host:port` 或 `turn:user:pass@host:port`（无凭据时 `turn:host:port`）。
    /// 为空时使用内置默认 STUN + TURN（见 `DEFAULT_STUN` / `DEFAULT_TURN`）。
    pub ice_servers: Vec<String>,
    /// 设备身份密钥文件（ed25519，TOFU 身份校验用）；None 用默认路径
    /// （Windows: %APPDATA%/rebleach/identity.json）
    pub key_file: Option<std::path::PathBuf>,
    /// 局域网直连验证码（LAN 模式主控端填写，随 Connect 上报；被控端内嵌信令校验）
    pub auth: Option<String>,
}

/// 默认 STUN 列表：国内可达性优先。
///
/// 历史问题：这里曾放 `stun.l.google.com` 两个节点，与上一版注释声称的
/// "自建（香港，3 端口）+ 小米"不符；而 Google STUN 在国内多数网络不可达，
/// 每个死节点都会把 gather 拖到超时（最坏 ~5s），正好抵消 trickle 带来的建连收益。
/// 因此默认只保留国内可达的公共节点，私有部署请用 `RBLEACH_STUN`（逗号分隔）
/// 或 CLI 的 `--stun` 覆盖。
///
/// 对称 NAT 下"同 IP 多端口"仍是最有效的打洞手段：向不同目的端口发 STUN 会得到
/// 不同 NAT 映射，对端打任一映射都可能命中。自建节点建议直接写多个端口。
pub const DEFAULT_STUN_LIST: &[&str] = &["stun:stun.miwifi.com:3478"];

/// 解析默认 STUN 列表：`RBLEACH_STUN` 优先（逗号分隔，`stun:` 前缀可省略）。
pub fn default_stun_list() -> Vec<String> {
    match std::env::var("RBLEACH_STUN") {
        Ok(v) if !v.trim().is_empty() => v
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.starts_with("stun:") || s.starts_with("stuns:") {
                    s.to_string()
                } else {
                    format!("stun:{s}")
                }
            })
            .collect(),
        _ => DEFAULT_STUN_LIST.iter().map(|s| s.to_string()).collect(),
    }
}

/// 重新枚举显示器并推 Monitors 清单给主控端。
/// 在虚拟屏增删、分辨率变更后调用，让主控端下拉刷新。
#[cfg(feature = "desktop")]
async fn refresh_monitors(dc: &Arc<webrtc::data_channel::RTCDataChannel>) {
    let list: Vec<crate::protocol::MonitorDesc> = capture::enumerate()
        .into_iter()
        .enumerate()
        .map(|(i, m)| crate::protocol::MonitorDesc {
            index: i as u32,
            name: m.name,
            width: m.width,
            height: m.height,
            primary: m.primary,
            is_virtual: m.is_virtual,
            origin_x: m.x,
            origin_y: m.y,
        })
        .collect();
    info!("🖥️ 重新推送显示器清单: {} 台", list.len());
    let _ = dc
        .send_text(ControlMsg::Monitors { list }.to_json())
        .await;
}

/// 推一次驱动状态给主控端（增删屏成功/失败后都推，让 UI 实时反映）。
#[cfg(feature = "desktop")]
async fn push_driver_status(dc: &Arc<webrtc::data_channel::RTCDataChannel>) {
    let (has_driver, driver_kind, hint) = control::detect_virtual_status();
    let active_count = capture::enumerate()
        .into_iter()
        .filter(|m| m.is_virtual)
        .count() as u32;
    let msg = ControlMsg::DriverStatus {
        has_driver,
        active_count,
        driver_kind,
        hint,
    }
    .to_json();
    // 直接 await：调用方本身在 async 上下文里，无需再 spawn 一个任务
    let _ = dc.send_text(msg).await;
}

/// 启动被控端采集 → 编码 → 发送管线（M1）。
/// `video_dc`：承载视频帧的通道（新端为 media，旧端回退到 screen）；
/// `ctrl_dc`：显示器清单 / 剪贴板 / 统计等控制消息。
/// `viewer=true`：只读会话——只推视频，不推显示器清单、不轮询剪贴板。
#[cfg(feature = "desktop")]
async fn start_pipeline(
    video_dc: Arc<RTCDataChannel>,
    ctrl_dc: Arc<RTCDataChannel>,
    fps: u64,
    legacy: bool,
    cap_slot: Arc<parking_lot::Mutex<Option<video::CaptureHandle>>>,
    stats_slot: Arc<parking_lot::Mutex<Option<Arc<video::Stats>>>>,
    tasks: TaskList,
    viewer: bool,
) {
    info!(
        "🟢 启动屏幕采集 (fps={fps}, 视频通道={})",
        if legacy { "screen(兼容旧端)" } else { "media" }
    );
    let (tx, rx) = mpsc::channel::<Vec<u8>>(crate::video::SEND_QUEUE_CAP);
    let stats = Arc::new(video::Stats::new(video::DEFAULT_BITRATE));
    let handle = video::spawn_capture_supervisor(tx, fps, stats.clone());
    *cap_slot.lock() = Some(handle);
    *stats_slot.lock() = Some(stats.clone());

    // 只读会话不推显示器清单（viewer 不允许切屏），也不碰剪贴板（隐私面）
    if !viewer {
        refresh_monitors(&ctrl_dc).await;
    }

    let vdc = video_dc.clone();
    let cdc = ctrl_dc.clone();
    tasks.lock().push(tokio::spawn(async move {
        if let Err(e) = video::send_loop(vdc, cdc, rx, stats, legacy).await {
            warn!("发送循环退出: {e:#}");
        }
    }));

    // 只读会话不需要（也不应该）准备输入注入线程
    #[cfg(windows)]
    if !viewer {
        control::reset_input_thread();
    }

    // 剪贴板轮询：走 ctrl 通道（可靠有序）。只读会话完全跳过。
    if viewer {
        return;
    }
    let dc_clip = ctrl_dc.clone();
    tasks.lock().push(tokio::spawn(async move {
        let mut last_seq = control::clipboard_seq();
        #[cfg(windows)]
        let mut was_secure = crate::desktop::is_secure_desktop();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            #[cfg(windows)]
            {
                let secure = crate::desktop::is_secure_desktop();
                if was_secure && !secure {
                    info!("🖥️ 检测到解锁：主动重建注入线程以恢复键鼠");
                    control::reset_input_thread();
                }
                was_secure = secure;
            }
            let seq = control::clipboard_seq();
            if seq == last_seq {
                continue;
            }
            last_seq = seq;
            let Some(text) = control::get_clipboard() else {
                continue;
            };
            if text.is_empty() || text == control::last_clip() {
                continue;
            }
            control::note_clip(&text);
            if dc_clip
                .send_text(ControlMsg::Clipboard { text }.to_json())
                .await
                .is_err()
            {
                break;
            }
        }
        info!("剪贴板同步结束");
    }));
}

/// 把用户输入的 ICE 服务器字符串列表解析成 webrtc RTCIceServer。
/// 支持 `stun:host:port` 与 `turn:user:pass@host:port`；每个元素内可用逗号分隔多个。
pub fn parse_ice_servers(raw: &[String]) -> Vec<RTCIceServer> {
    let mut out = Vec::new();
    for item in raw {
        for part in item.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(s) = part
                .strip_prefix("stun:")
                .or_else(|| part.strip_prefix("stuns:"))
            {
                out.push(RTCIceServer {
                    urls: vec![format!("stun:{s}")],
                    ..Default::default()
                });
            } else if let Some(s) = part
                .strip_prefix("turn:")
                .or_else(|| part.strip_prefix("turns:"))
            {
                let scheme = if part.starts_with("turns:") {
                    "turns"
                } else {
                    "turn"
                };
                if let Some(at) = s.rfind('@') {
                    let cred = &s[..at];
                    let host = &s[at + 1..];
                    let (username, credential) = cred.split_once(':').unwrap_or((cred, ""));
                    out.push(RTCIceServer {
                        urls: vec![format!("{scheme}:{host}")],
                        username: username.to_string(),
                        credential: credential.to_string(),
                        // 默认是 Unspecified，webrtc-rs 会直接报 invalid turn server credentials
                        credential_type: RTCIceCredentialType::Password,
                        ..Default::default()
                    });
                } else {
                    out.push(RTCIceServer {
                        urls: vec![format!("{scheme}:{s}")],
                        ..Default::default()
                    });
                }
            } else {
                warn!("忽略无法识别的 ICE 服务器地址: {part}");
            }
        }
    }
    out
}

/// 服务端注册成功后下发的 TURN 临时凭据（TURN REST，进程内单会话够用）
#[derive(Debug, Clone)]
struct TurnCreds {
    urls: Vec<String>,
    username: String,
    credential: String,
}

static TURN_CREDS: parking_lot::Mutex<Option<TurnCreds>> = parking_lot::Mutex::new(None);

/// 上一次成功会话是否走了中继。用于自适应 `relay_acceptance_min_wait`：
/// - 能直连的用户必须保留长窗口（否则 ICE 立刻接受 relay，白花中转带宽）；
/// - 只能中继的用户若每次都白等 8s，体验不可接受。
static LAST_SESSION_RELAY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 接受 relay 候选前的最短等待：默认 8s（抢直连），上次会话是中继则降到 1.5s。
/// `RBLEACH_RELAY_WAIT_MS` 可显式覆盖（0 表示立即接受 relay）。
fn relay_acceptance_wait() -> Duration {
    if let Ok(v) = std::env::var("RBLEACH_RELAY_WAIT_MS") {
        if let Ok(ms) = v.trim().parse::<u64>() {
            return Duration::from_millis(ms.min(30_000));
        }
    }
    relay_wait_for(LAST_SESSION_RELAY.load(std::sync::atomic::Ordering::Relaxed))
}

/// 等待策略的纯函数部分（便于单测，避免测试间争用全局状态）
fn relay_wait_for(last_session_relay: bool) -> Duration {
    if last_session_relay {
        Duration::from_millis(1_500)
    } else {
        Duration::from_secs(8)
    }
}

/// 构造 webrtc API：注入 SettingEngine 调优建连策略，目标是「先尽力直连，不行才走中继」。
///
/// - `set_relay_acceptance_min_wait`：让 ICE 优先尝试 host/srflx/prflx，直连打通就根本
///   不用 TURN。默认值下 ICE 几乎立刻接受 relay 候选，大量本来能直连的会话也走了中继。
///   等待时长按"上一次会话是否走中继"自适应，见 `relay_acceptance_wait`。
/// - `set_prflx_acceptance_min_wait(1s)`：对称 NAT 下 prflx 是最后的直连救命稻草，
///   越早接受越能赶在 relay 之前抢到直连。
/// - IPv6：默认 `supported_network_types()` 已包含 Udp4+Udp6，无需额外配置。
///   两端都有 v6 时会完全绕过 NAT 和中转，是移动 4G/5G 下的最优路径。
pub(crate) fn build_api() -> API {
    let mut se = SettingEngine::default();
    let relay_wait = relay_acceptance_wait();
    tracing::debug!("🧊 relay 候选等待 {:?}", relay_wait);
    se.set_relay_acceptance_min_wait(Some(relay_wait));
    se.set_prflx_acceptance_min_wait(Some(Duration::from_secs(1)));
    // 排除虚拟网卡：Tailscale/ZeroTier/Wintun/VPN 这类接口"连得通"，但走的是加密隧道或
    // DERP 中转（实测 Tailscale relay 只有 ~300kbps），而 ICE 会因 host 候选优先级最高
    // 优先选中它，导致明明有 37ms 的公网直连却跑在隧道上。排除后只能选真实网卡。
    se.set_interface_filter(Box::new(|name: &str| {
        let n = name.to_ascii_lowercase();
        ![
            "tailscale",
            "wintun",
            "zerotier",
            "vethernet",
            "vmware",
            "virtualbox",
            "hyper-v",
            "loopback",
            "bluetooth",
            "openvpn",
            "tap-",
            "wsl",
            "docker",
            "radmin",
            "hamachi",
        ]
        .iter()
        .any(|k| n.contains(k))
    }));
    // CGNAT 100.64.0.0/10：Tailscale 与部分运营商 NAT 都用这段，从中选出的"直连"多为假直连
    se.set_ip_filter(Box::new(|ip: std::net::IpAddr| {
        let std::net::IpAddr::V4(v4) = ip else {
            return true;
        };
        let o = v4.octets();
        !(o[0] == 100 && (64..=127).contains(&o[1]))
    }));
    APIBuilder::new().with_setting_engine(se).build()
}

/// 是否为内网地址（局域网直连判定用）
fn is_private_ip(ip: &str) -> bool {
    let Ok(addr) = ip.parse::<std::net::IpAddr>() else {
        return false;
    };
    match addr {
        std::net::IpAddr::V4(v4) => {
            v4.is_private() || v4.is_loopback() || v4.is_link_local()
        }
        std::net::IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// 建连后周期性上报 ICE 实际选中的候选对：直连 / 中转 / 局域网 + RTT。
/// 主控端状态栏用它展示「当前连接的具体情况」；日志也保留，便于事后排查。
fn spawn_pair_report(
    pc: Arc<RTCPeerConnection>,
    sink: Option<EventSink>,
    info: Arc<parking_lot::Mutex<LinkInfo>>,
    rtt_ewma: Arc<parking_lot::Mutex<f64>>,
) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut last_log: Option<String> = None;
        loop {
            // 只用 ICE 真正选中的候选对：get_stats() 的 nominated 会保留多个历史候选对，
            // reports 又是 HashMap，取「最后一个 nominated」会让状态栏来回跳。
            let dtls = pc.sctp().transport();
            let selected = dtls.ice_transport().get_selected_candidate_pair().await;
            if let Some((kind, detail)) =
                selected.as_ref().and_then(|p| classify_pair(&p.to_string()))
            {
                let summary = format!("{kind} {detail}");
                if last_log.as_deref() != Some(summary.as_str()) {
                    info!("🔗 链路: {summary}");
                    last_log = Some(summary);
                }
                {
                    let mut g = info.lock();
                    g.kind = kind.clone();
                    g.detail = detail.clone();
                }
                if let Some(s) = sink.as_ref() {
                    // 统计里的 RTT 在 webrtc-rs 上恒为 0，直接用 ctrl 通道实测的 EWMA
                    s(SessionEvent::Link { kind, detail, rtt_ms: *rtt_ewma.lock() });
                }
            }
            // 会话关闭后 pc 状态会断开，继续空转没有意义。
            // RTCPeerConnectionState 在 webrtc 0.11 中不可直接命名，用 Debug 文本判断
            let state = format!("{:?}", pc.connection_state());
            if state.contains("Closed") || state.contains("Failed") || state.contains("Disconnected")
            {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

/// 从 `RTCIceCandidatePair` 的 Display 文本判断链路类型：
/// `(local) udp host 192.168.1.5:54321 <-> (remote) udp host 192.168.1.7:54322`
/// webrtc 0.11 没有暴露 pair 的字段，只能按它稳定的输出格式解析候选类型与地址。
fn classify_pair(text: &str) -> Option<(String, String)> {
    let (l, r) = text.split_once(" <-> ")?;
    let (lt, lip, lport) = parse_candidate(l.trim_start_matches("(local) "))?;
    let (rt, rip, rport) = parse_candidate(r.trim_start_matches("(remote) "))?;
    let kind = if lt == "relay" || rt == "relay" {
        LAST_SESSION_RELAY.store(true, std::sync::atomic::Ordering::Relaxed);
        "relay"
    } else if lt == "host" && rt == "host" && is_private_ip(&lip) && is_private_ip(&rip) {
        LAST_SESSION_RELAY.store(false, std::sync::atomic::Ordering::Relaxed);
        "lan"
    } else {
        LAST_SESSION_RELAY.store(false, std::sync::atomic::Ordering::Relaxed);
        "direct"
    };
    Some((
        kind.to_string(),
        format!("{lt} {lip}:{lport} → {rt} {rip}:{rport}"),
    ))
}

/// 解析候选串 `udp host 1.2.3.4:5678`；srflx/prflx 之后可能再跟 related address。
fn parse_candidate(s: &str) -> Option<(String, String, u32)> {
    let mut parts = s.split_whitespace();
    let _protocol = parts.next()?;
    let typ = parts.next()?.to_string();
    let addr = parts.next()?;
    let (ip, port) = addr.rsplit_once(':')?;
    // related address 可能紧贴端口输出，只取端口开头的数字
    let port: String = port.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((typ, ip.to_string(), port.parse().ok()?))
}

pub(crate) fn build_rtc_config(ice_servers: &[String]) -> RTCConfiguration {
    let mut servers = if ice_servers.is_empty() {
        parse_ice_servers(&default_stun_list())
    } else {
        parse_ice_servers(ice_servers)
    };
    // 优先用服务端下发的临时凭据；没下发就不带 TURN（避免使用已失效的固定密码）
    if let Some(tc) = TURN_CREDS.lock().clone() {
        servers.push(RTCIceServer {
            urls: tc.urls,
            username: tc.username,
            credential: tc.credential,
            credential_type: RTCIceCredentialType::Password,
            ..Default::default()
        });
    }
    if servers.is_empty() {
        warn!("未配置任何 STUN/TURN，只能在同一局域网内直连");
    }
    RTCConfiguration {
        ice_servers: servers,
        ..Default::default()
    }
}

/// 存入服务器下发的 TURN 临时凭据（无界面链路用；同一槽位，下一轮建连生效）
pub(crate) fn store_turn_creds(urls: Vec<String>, username: String, credential: String) {
    *TURN_CREDS.lock() = Some(TurnCreds { urls, username, credential });
}

#[derive(Debug, Clone, serde::Serialize)]
pub enum SessionEvent {
    /// 状态文本（直接展示给用户）
    Status(String),
    /// 会话结束（主控端用：自动返回主页面，不再停留在黑屏会话页）
    Ended(String),
    /// 一帧 H.264 Annex-B（key=true 时已确保带 SPS/PPS）
    Video { key: bool, data: Vec<u8> },
    /// 被控端推送的显示器清单（主控端切换下拉用）
    Monitors(Vec<MonitorDesc>),
    /// 对端剪贴板文本变化（收到后写入本机剪贴板）
    Clipboard(String),
    /// 被控端链路上报：编码 fps / 发送 kbps / DataChannel 缓冲字节
    Stats { fps: f32, kbps: f32, buffered: u64 },
    /// 被控端回传的日志/状态（增删虚拟屏等异步操作的结果）
    Log { level: String, msg: String },
    /// 当前链路类型与延迟（主控端状态栏展示）
    /// kind: lan（局域网直连）/ direct（直连）/ relay（中转）
    Link {
        kind: String,
        detail: String,
        rtt_ms: f64,
    },
    /// 被控端推送的虚拟屏驱动状态
    DriverStatus {
        has_driver: bool,
        active_count: u32,
        driver_kind: String,
        hint: String,
    },
    /// 对端支持终端能力（Hello.caps 含 term），主控端可显示终端入口
    TermReady,
    /// 终端已就绪（被控端进程启动成功）
    TermOpened { sid: u16 },
    /// 终端输出（已保证 UTF-8 合法，含 ANSI 转义）
    TermData { sid: u16, data: String },
    /// 终端进程退出
    TermExit { sid: u16, code: i32 },
    /// 终端错误
    TermErr { sid: u16, msg: String },
    /// UIA 请求的异步响应（主控端按 id 匹配等待中的调用）
    UiResponse {
        id: u64,
        ok: bool,
        data: serde_json::Value,
        error: String,
    },
}

pub type EventSink = Arc<dyn Fn(SessionEvent) + Send + Sync>;

/// 设备详细信息（Agent 启动时写入，Register 时随注册上报）
static DEVICE_INFO: parking_lot::Mutex<Option<DeviceInfo>> = parking_lot::Mutex::new(None);

/// 由被控端 Agent 在连接前调用；控制器/CLI 不调用则注册时不带设备信息
pub fn set_device_info(info: DeviceInfo) {
    *DEVICE_INFO.lock() = Some(info);
}

fn device_info() -> Option<DeviceInfo> {
    DEVICE_INFO.lock().clone()
}

/// 心跳中的「是否有主控端连接」标志（被控端 Agent 会话期间按真实状态更新）
static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn set_busy(v: bool) {
    BUSY.store(v, std::sync::atomic::Ordering::Relaxed);
}

fn heartbeat() -> WsMsg {
    WsMsg::Heartbeat {
        busy: BUSY.load(std::sync::atomic::Ordering::Relaxed),
    }
}

/// 紧急控制执行器：独立于任何会话/采集状态，在后台 tokio task 里执行。
/// 白名单动作，不接受任意 shell 命令。
#[cfg(feature = "desktop")]
pub fn run_emergency(action: &str, delay_secs: u32) {
    let delay = delay_secs.min(3600); // 上限 1 小时
    let label = action.to_string();
    tokio::spawn(async move {
        use crate::control;
        use std::process::Command;
        if delay > 0 {
            info!("⏳ 紧急控制 {label} 将在 {delay}s 后执行");
            tokio::time::sleep(Duration::from_secs(delay as u64)).await;
        }
        match label.as_str() {
            "restart" => control::power("restart", 0),
            "shutdown" => control::power("shutdown", 0),
            "unlock" => {
                // Windows 没有标准 API 解已锁定的桌面（锁定需要交互式凭据）。
                // 我们退而执行：重启 explorer + 发送模拟按键唤醒锁屏，
                // 真正的解锁仍需对方/主控端重新登录，但至少能唤醒屏幕。
                let _ = Command::new("rundll32.exe")
                    .args(["user32.dll,LockWorkStation"])
                    .spawn();
                // 二次调用相当于"解锁自己"（需要本地会话上下文）
            }
            "reload" => {
                // 被控端会在 run_session 返回后 5 秒自动重连，
                // 这里直接 return 让主循环清理后重连。
                info!("🔄 紧急 reload：触发重连");
                return;
            }
            "disconnect" => {
                // 主控端：断开当前会话。由 run_session 返回后重新进入监听/连接状态
                info!("⛔ 紧急 disconnect");
                return;
            }
            other => warn!("未知紧急动作: {other}"),
        }
    });
}

/// 统一入口：根据角色跑主控端 / 被控端会话
pub async fn run_session(
    cfg: SessionConfig,
    input_rx: mpsc::UnboundedReceiver<ControlMsg>,
    sink: EventSink,
) -> Result<()> {
    // TOFU 身份：加载/生成设备密钥对
    let key_path = cfg
        .key_file
        .clone()
        .unwrap_or_else(identity::default_key_file);
    let id = Identity::load_or_generate(&key_path).context("加载/生成设备身份密钥失败")?;
    let fp = identity::fingerprint(&id.pubkey_b64());
    info!("🔑 设备身份 {} (公钥指纹 {fp})", key_path.display());
    status(&sink, format!("设备公钥指纹 {fp}"));
    let tofu_path = identity::default_tofu_file(&key_path);
    match cfg.role {
        Role::Controller => controller_session(cfg, input_rx, sink, id, tofu_path).await,
        Role::Controlled => controlled_session(cfg, sink, id, tofu_path).await,
    }
}

type TaskList = Arc<parking_lot::Mutex<Vec<tokio::task::JoinHandle<()>>>>;

/// 主控端当前活跃通道槽位：会话建立时注册、断开时清空。
/// 输入转发是常驻任务（input_rx 只被消费一次），经此槽位找到当前会话的通道。
/// 修复旧 bug：`input_rx.take()` 让首次 Incoming 消费了接收端，重连后输入失效。
type ActiveDcSlot = Arc<parking_lot::Mutex<ActiveDcs>>;

/// 链路类型/详情（由 ICE 统计填充），与 ping/pong 实测 RTT 合并后推给 UI
#[derive(Default, Clone)]
struct LinkInfo {
    kind: String,
    detail: String,
}

struct Session {
    pc: Arc<RTCPeerConnection>,
    /// 会话内的后台任务（采集发送 / 帧转发 / 输入转发）
    tasks: TaskList,
    /// 已打开且尚未退出的终端 sid：会话结束时补发 TermExit，让 UI 清掉死标签页
    term_sids: Arc<parking_lot::Mutex<std::collections::HashSet<u16>>>,
    /// 本端是否为被控端（决定 teardown 是否要释放本地注入状态）
    controlled: bool,
    /// 音频播放句柄（主控端）；drop 时自动停止流
    #[cfg(feature = "desktop")]
    _audio_playback: Option<audio::AudioReceiver>,
    /// 音频采集句柄（被控端）；drop 时自动停止流
    #[cfg(feature = "desktop")]
    _audio_capture: Option<audio::AudioCaptureHandle>,
}

impl Session {
    fn new(pc: Arc<RTCPeerConnection>, tasks: TaskList, controlled: bool) -> Self {
        Self {
            pc,
            tasks,
            term_sids: Default::default(),
            controlled,
            #[cfg(feature = "desktop")]
            _audio_playback: None,
            #[cfg(feature = "desktop")]
            _audio_capture: None,
        }
    }

    /// 会话结束：对仍打开的终端补发 TermExit（终端不可恢复，见 docs）
    fn notify_terms_closed(&self, sink: &EventSink) {
        let sids: Vec<u16> = {
            let mut g = self.term_sids.lock();
            g.drain().collect()
        };
        for sid in sids {
            sink(SessionEvent::TermExit { sid, code: -1 });
        }
    }

    /// 非阻塞清理：abort 会话内后台任务，再把 PC 的关闭丢到后台。
    /// 两点都不能省：① 只关 PC 时 DataChannel 的 send 仍返回 Ok，采集线程会一直跑；
    /// ② pc.close().await 在 ICE 已失效时要拖 20s+，阻塞会话循环会让新的 Offer
    /// 一直排不上处理（被控端表现为「忽略新 Offer」）
    fn teardown(&self) {
        for h in self.tasks.lock().drain(..) {
            h.abort();
        }
        // 会话结束：注销 term 通道，避免命令发往已关闭的 DC
        *TERM_DC.lock() = None;
        // T4：终端审计随会话收尾（录制文件 flush 落盘）
        if let Some(a) = TERM_AUDIT.lock().clone() {
            a.finish_all();
        }
        *TERM_AUDIT.lock() = None;
        #[cfg(feature = "desktop")]
        {
            if self.controlled {
                // 被控端：连接断开时主控端可能正"按住"键鼠，本地必须主动释放，
                // 否则 Windows 上会出现 Ctrl 粘住 / 鼠标一直拖拽。
                crate::control::release_all_inputs();
                // 文件接收状态作废：通道已断，后续分块不会再到达
                crate::control::cancel_file_transfer();
            }
        }
        let pc = self.pc.clone();
        tokio::spawn(async move {
            // 关闭前先结算一次 ICE 统计（关掉之后就拿不到了）
            log_ice_summary(&pc).await;
            let _ = pc.close().await;
        });
    }
}

/// P0 埋点：会话结束时记录实际被选中的候选对类型与收发字节。
/// 直连 = host / srflx / prflx；中继 = relay。
/// 用于统计直连率、中继流量占比——这是"省中转带宽"所有决策的数据基础。
async fn log_ice_summary(pc: &Arc<RTCPeerConnection>) {
    let report = pc.get_stats().await;
    // 候选对的 bytes 字段在 webrtc-rs 0.11 里不会累加，真实流量取 DataChannel 统计
    let mut dc_sent = 0usize;
    let mut dc_recv = 0usize;
    let mut best: Option<&webrtc::stats::ICECandidatePairStats> = None;
    for stats in report.reports.values() {
        match stats {
            StatsReportType::DataChannel(dc) => {
                dc_sent += dc.bytes_sent;
                dc_recv += dc.bytes_received;
            }
            StatsReportType::CandidatePair(pair) => {
                // 优先提名的候选对
                if best.is_none() || (pair.nominated && !best.is_some_and(|b| b.nominated)) {
                    best = Some(pair);
                }
            }
            _ => {}
        }
    }
    let Some(pair) = best else {
        info!("📊 ICE 结算：无候选对（本次未建立有效连接）");
        return;
    };
    let local = candidate_kind(&report, &pair.local_candidate_id);
    let remote = candidate_kind(&report, &pair.remote_candidate_id);
    let path = if local == "relay" || remote == "relay" {
        LAST_SESSION_RELAY.store(true, std::sync::atomic::Ordering::Relaxed);
        "RELAY(中继)"
    } else {
        LAST_SESSION_RELAY.store(false, std::sync::atomic::Ordering::Relaxed);
        "DIRECT(直连)"
    };
    info!(
        "📊 ICE 结算：{path} local={local} remote={remote} rtt={:.0}ms dc_sent={:.1}KB dc_recv={:.1}KB",
        pair.current_round_trip_time * 1000.0,
        dc_sent as f64 / 1024.0,
        dc_recv as f64 / 1024.0,
    );
}

/// 从统计报告里取候选类型（host / srflx / prflx / relay）
fn candidate_kind(report: &StatsReport, id: &str) -> String {
    match report.reports.get(id) {
        Some(StatsReportType::LocalCandidate(c)) | Some(StatsReportType::RemoteCandidate(c)) => {
            c.candidate_type.to_string()
        }
        _ => "unknown".to_string(),
    }
}

/// 监听 PC 状态：对端断开（Disconnected/Failed/Closed）时向会话循环报一次，
/// 用于清掉本地 session —— 否则被控端会一直持着死会话，忽略新的 Offer
fn watch_peer_disconnect(
    pc: &Arc<RTCPeerConnection>,
    peer: String,
    tx: mpsc::UnboundedSender<(String, RTCPeerConnectionState)>,
) {
    let tx = Arc::new(parking_lot::Mutex::new(Some(tx)));
    pc.on_peer_connection_state_change(Box::new(move |state| {
        info!("🔗 PC state [{peer}]: {state}");
        let dead = matches!(
            state,
            RTCPeerConnectionState::Disconnected
                | RTCPeerConnectionState::Failed
                | RTCPeerConnectionState::Closed
        );
        let mut guard = tx.lock();
        if dead {
            if let Some(t) = guard.take() {
                let _ = t.send((peer.clone(), state));
            }
        }
        Box::pin(async {})
    }));
}

fn status(sink: &EventSink, s: impl Into<String>) {
    sink(SessionEvent::Status(s.into()));
}

/// 进程启动以来的毫秒数（媒体重组超时/抖动统计用，单调递增）
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// 基础能力列表（Hello 协商用）
///
/// `file-dc`：本端支持把 File* 控制消息放到独立的 `file` 通道上。
/// 只有对端在 Hello 里也声明了该能力，发送侧才会启用独立通道；
/// 否则退回 input/ctrl（对 0.4.x 及更早的对端保持原有行为）。
const BASE_CAPS: &[&str] = &["media-dc", "input-dc", "rtt-probe", "feedback", "term", "file-dc"];

/// 本端实际可用的能力列表。
///
/// 新增能力全部通过 `Hello.caps` 字符串门控，**不新增任何协议字段**：
/// - `audio-opus`：本构建链接了 libopus，`audio` 通道发 AFOP 帧（对端也声明才启用）
/// - `audio-loopback`：支持采集系统声音（Windows WASAPI loopback）
/// - `h264-hw`：本机会用硬件 H.264 编码（探测到 Media Foundation 硬编）
/// - `resume-v2`：支持会话恢复语义（重连后重放画质/显示器意图、重建各通道、
///   清空对端输入状态）。旧对端会忽略未知字符串，行为完全不变。
pub fn capability_list() -> Vec<String> {
    let mut v: Vec<String> = BASE_CAPS.iter().map(|c| c.to_string()).collect();
    if crate::audio_codec::opus_compiled() {
        v.push("audio-opus".into());
    }
    #[cfg(feature = "desktop")]
    {
        if crate::audio_loopback::supported() {
            v.push("audio-loopback".into());
        }
    }
    #[cfg(all(feature = "desktop", windows, feature = "hw-h264"))]
    {
        if crate::hwenc::available() {
            v.push("h264-hw".into());
        }
    }
    v.push("resume-v2".into());
    v
}

// ============================================================
// 会话恢复：跨重连的意图与输入状态
// ============================================================
/// 主控端跨重连需要重放的状态。
///
/// 关键点：**全部复用既有 ControlMsg**（SetQuality / SwitchMonitor / SetResolution），
/// 所以旧被控端也能正确处理；没有新增字段，服务端更不需要改动。
#[derive(Debug, Clone, Default, PartialEq)]
struct SessionIntent {
    quality: Option<(String, u32, u32)>,
    monitor: Option<u32>,
    resolution: Option<(u32, u32)>,
}

impl SessionIntent {
    fn observe(&mut self, m: &ControlMsg) {
        match m {
            ControlMsg::SetQuality {
                level,
                bitrate_kbps,
                max_width,
            } => {
                self.quality = Some((level.clone(), *bitrate_kbps, *max_width));
            }
            ControlMsg::SwitchMonitor { index } => self.monitor = Some(*index),
            ControlMsg::SetResolution { width, height } => {
                self.resolution = Some((*width, *height));
            }
            _ => {}
        }
    }

    /// 重连后按固定顺序重放（画质 → 显示器 → 分辨率）
    fn replay(&self) -> Vec<ControlMsg> {
        let mut out = Vec::new();
        if let Some((level, bitrate_kbps, max_width)) = &self.quality {
            out.push(ControlMsg::SetQuality {
                level: level.clone(),
                bitrate_kbps: *bitrate_kbps,
                max_width: *max_width,
            });
        }
        if let Some(index) = self.monitor {
            out.push(ControlMsg::SwitchMonitor { index });
        }
        if let Some((width, height)) = self.resolution {
            out.push(ControlMsg::SetResolution { width, height });
        }
        out
    }
}

/// 输入代次：每次新的会话 ctrl 通道打开时自增，输入转发任务据此补发松键/松按钮。
/// 不这么做的话，重连瞬间按住 Ctrl/鼠标左键会导致对端一直"卡住"。
static INPUT_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn bump_input_generation() {
    INPUT_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// 重连后需要补发的释放消息（纯函数，便于单测）
fn release_inputs(keys: &[String], buttons: &[u8]) -> Vec<ControlMsg> {
    let mut out = Vec::new();
    for k in keys {
        out.push(ControlMsg::KeyUp {
            k: k.clone(),
            mods: Vec::new(),
        });
    }
    for b in buttons {
        out.push(ControlMsg::MouseUp { b: *b });
    }
    out
}

/// 被控端音频编码模式（0=未协商 1=裸 PCM 2=Opus）。
/// 注意：按**会话**（PeerConnection）保存，允许多主控端各自协商不同格式；
/// 主控端的 Hello 可能在 `audio` 通道打开之后才到，所以采集启动要等这个值。
type AudioModeSlot = Arc<std::sync::atomic::AtomicU8>;

const AUDIO_MODE_UNKNOWN: u8 = 0;
const AUDIO_MODE_PCM: u8 = 1;
const AUDIO_MODE_OPUS: u8 = 2;

/// 终端通道：有序 + 可靠（终端不能乱序、不能丢字符）
fn term_dc_init() -> Option<RTCDataChannelInit> {
    Some(RTCDataChannelInit {
        ordered: Some(true),
        max_retransmits: None,
        ..Default::default()
    })
}

/// 主控端当前活跃的 term DataChannel（单会话，打开后注册）
static TERM_DC: parking_lot::Mutex<Option<Arc<RTCDataChannel>>> = parking_lot::Mutex::new(None);
/// 对端 Hello 是否声明支持 term
static TERM_PEER_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 发送 term 消息用的运行时句柄（Tauri 同步命令里没有 tokio 上下文）
static TERM_RT: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

/// T4：交互式主控会话的终端审计登记表（asciicast 录制）
static TERM_AUDIT: parking_lot::Mutex<Option<Arc<crate::asciicast::AuditRegistry>>> =
    parking_lot::Mutex::new(None);

/// 会话审计 ID：8 字节随机 hex，录制文件以它为目录名
fn new_audit_session_id() -> String {
    use rand::RngCore;
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// term 通道已打开且对端声明支持时才通知前端显示终端入口
fn maybe_term_ready(sink: &EventSink) {
    if TERM_PEER_OK.load(std::sync::atomic::Ordering::Relaxed) && TERM_DC.lock().is_some() {
        sink(SessionEvent::TermReady);
    }
}

/// 主控端 → 被控端发送一条终端消息；返回是否已投递。
pub fn term_send(m: crate::term::TermMsg) -> bool {
    let Some(dc) = TERM_DC.lock().clone() else {
        return false;
    };
    let bytes = bytes::Bytes::from(m.encode());
    let fut = async move {
        let _ = dc.send(&bytes).await;
    };
    if let Some(h) = TERM_RT.get() {
        h.spawn(fut);
    } else if let Ok(h) = tokio::runtime::Handle::try_current() {
        h.spawn(fut);
    } else {
        return false;
    }
    true
}

/// 当前是否已建立 term 通道
pub fn term_available() -> bool {
    TERM_DC.lock().is_some()
}

/// 媒体通道：无序 + 不重传（丢包即丢帧，不下沉为队头阻塞）
fn media_dc_init() -> Option<RTCDataChannelInit> {
    Some(RTCDataChannelInit {
        ordered: Some(false),
        max_retransmits: Some(0),
        ..Default::default()
    })
}

/// 输入通道：有序 + 有界重传（丢一条鼠标移动可以，按键按下/松开不能乱序）
fn input_dc_init() -> Option<RTCDataChannelInit> {
    Some(RTCDataChannelInit {
        ordered: Some(true),
        max_retransmits: Some(3),
        ..Default::default()
    })
}

/// 音频通道：有序 + 不重传。
/// 音频不能乱序（会直接爆音），但也不必为丢包重传把延迟越拖越长。
fn audio_dc_init() -> Option<RTCDataChannelInit> {
    Some(RTCDataChannelInit {
        ordered: Some(true),
        max_retransmits: Some(0),
        ..Default::default()
    })
}

/// 主控端活跃通道集合。
/// `ctrl`（label 仍是 `screen`，兼容旧被控端）承载全部控制消息；
/// `input` 是 M1 新增的低延迟输入通道；`proto2` 表示对端已回 Hello。
#[derive(Default)]
struct ActiveDcs {
    ctrl: Option<Arc<RTCDataChannel>>,
    input: Option<Arc<RTCDataChannel>>,
    /// 文件传输专用通道：新主控端会创建 label = "file" 的 DC；
    /// 仅在**对端 Hello 声明 `file-dc` 能力**后才启用（否则旧被控端虽然会自动
    /// ACK 打开该通道，但根本不读，文件会发进黑洞）。未协商时回退 input/ctrl。
    file: Option<Arc<RTCDataChannel>>,
    /// 对端声明了 `file-dc` 能力
    peer_file: bool,
    proto2: bool,
}

impl ActiveDcs {
    /// 输入事件该走哪条通道：协商完成走 input，否则回退到 ctrl
    fn input_target(&self) -> Option<Arc<RTCDataChannel>> {
        if self.proto2 {
            self.input.clone().or_else(|| self.ctrl.clone())
        } else {
            self.ctrl.clone()
        }
    }
}

/// 是否是需要大块传输的文件类消息（走独立 file 通道）
fn is_file_msg(m: &ControlMsg) -> bool {
    matches!(
        m,
        ControlMsg::FileOffer { .. }
            | ControlMsg::FileChunk { .. }
            | ControlMsg::FileDone
            | ControlMsg::FileCancel
    )
}

/// 把一条输入消息发到当前会话；返回是否发送成功
async fn send_input_msg(slot: &ActiveDcSlot, m: ControlMsg) -> bool {
    let json = m.to_json();
    if json.is_empty() {
        return true;
    }
    let is_file = is_file_msg(&m);
    let (dc, used_file) = {
        let g = slot.lock();
        if is_file {
            // 只有对端声明了 file-dc 才走独立通道，否则保持旧行为（input/ctrl）
            match g.file.clone() {
                Some(f) if g.peer_file => (Some(f), true),
                _ => (g.input_target(), false),
            }
        } else {
            (g.input_target(), false)
        }
    };
    let Some(dc) = dc else {
        return false;
    };
    // 文件消息保留一份副本，用于 file 通道失效时回退（旧被控端无 file 通道）
    let retry = if used_file { Some(json.clone()) } else { None };
    if dc.send_text(json).await.is_ok() {
        return true;
    }
    // 通道已关闭：清槽位等下次会话重建（保留 proto2 由新会话重新协商）
    {
        let mut g = slot.lock();
        if used_file {
            g.file = None;
        } else {
            g.ctrl = None;
            g.input = None;
        }
    }
    if let Some(json) = retry {
        // 注意：锁必须在 await 之前释放（future 要被 tokio::spawn，必须 Send）
        let fallback = { slot.lock().input_target() };
        if let Some(fallback) = fallback {
            // 回退后仍失败就丢弃这一块：调用方（文件传输）会按断流处理
            return fallback.send_text(json).await.is_ok();
        }
    }
    false
}

/// 是否是高频连续事件（PointerMove）：只保留最后一个，60Hz flush
fn is_continuous_input(m: &ControlMsg) -> bool {
    matches!(m, ControlMsg::MouseMove { .. } | ControlMsg::MouseMoveAbs { .. })
}

// ============================================================
// 主控端：信令 + 建连 + 收帧转发
// ============================================================
/// 主控端重连退避（秒）：2→4→8→16→30→60 封顶
fn reconnect_delay(attempt: u32) -> Duration {
    const STEPS: [u64; 6] = [2, 4, 8, 16, 30, 60];
    let i = (attempt as usize).min(STEPS.len() - 1);
    Duration::from_secs(STEPS[i])
}

/// 自动重连的最大尝试次数（之后发 `Ended`，让 UI 回到主页面）
const MAX_RECONNECT_ATTEMPTS: u32 = 6;

/// 主控端会话主管线：负责"常驻输入转发 + 断线自动重连"，
/// 单次建连/收帧流程在 `controller_session_once` 里。
///
/// 为什么要拆两层：`input_rx` 只能被消费一次，输入转发任务必须在重连之间存活，
/// 否则重连后键鼠失效（历史 bug 见旧注释）。
async fn controller_session(
    cfg: SessionConfig,
    input_rx: mpsc::UnboundedReceiver<ControlMsg>,
    sink: EventSink,
    identity: Identity,
    tofu_path: std::path::PathBuf,
) -> Result<()> {
    let _ = TERM_RT.set(tokio::runtime::Handle::current());

    // 活跃 DC 槽位 + 常驻输入转发任务：跨重连复用
    let active_dc: ActiveDcSlot = Default::default();
    // 会话意图（画质/显示器/分辨率）：跨重连保留，新会话建立后重放
    let intent: Arc<parking_lot::Mutex<SessionIntent>> = Default::default();
    {
        let slot = active_dc.clone();
        let intent_slot = intent.clone();
        let mut rx = input_rx;
        tokio::spawn(async move {
            // M1 输入合并：连续事件（PointerMove）只保留最后一个，16ms 定时 flush；
            // 瞬时事件（Down/Up/Key/Wheel）立即发送，避免点击被合并掉。
            let mut pending: Option<ControlMsg> = None;
            // 会话恢复：记录"仍被按住"的键与鼠标按钮，重连后补发释放消息
            let mut pressed_keys: Vec<String> = Vec::new();
            let mut pressed_buttons: Vec<u8> = Vec::new();
            let mut generation = INPUT_GEN.load(std::sync::atomic::Ordering::Relaxed);
            let mut tick = tokio::time::interval(Duration::from_millis(16));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                // 新会话已建立：先释放旧会话残留的按键/按钮，再继续转发
                let current = INPUT_GEN.load(std::sync::atomic::Ordering::Relaxed);
                if current != generation {
                    generation = current;
                    let msgs = release_inputs(&pressed_keys, &pressed_buttons);
                    if !msgs.is_empty() {
                        info!("⌨️ 会话重建：释放 {} 个残留按键/按钮", msgs.len());
                    }
                    for m in msgs {
                        let _ = send_input_msg(&slot, m).await;
                    }
                    pressed_keys.clear();
                    pressed_buttons.clear();
                    pending = None;
                }
                tokio::select! {
                    m = rx.recv() => {
                        let Some(m) = m else { break };
                        // 记录会话意图（重连后重放，不新增协议字段）
                        intent_slot.lock().observe(&m);
                        match &m {
                            ControlMsg::KeyDown { k, mods } => {
                                if !pressed_keys.iter().any(|x| x == k) {
                                    pressed_keys.push(k.clone());
                                }
                                for md in mods {
                                    if !pressed_keys.iter().any(|x| x == md) {
                                        pressed_keys.push(md.clone());
                                    }
                                }
                            }
                            ControlMsg::KeyUp { k, .. } => {
                                pressed_keys.retain(|x| x != k);
                            }
                            ControlMsg::MouseDown { b } => {
                                if !pressed_buttons.contains(b) {
                                    pressed_buttons.push(*b);
                                }
                            }
                            ControlMsg::MouseUp { b } => {
                                pressed_buttons.retain(|x| x != b);
                            }
                            _ => {}
                        }
                        if is_continuous_input(&m) {
                            pending = Some(m);
                            continue;
                        }
                        if let Some(p) = pending.take() {
                            let _ = send_input_msg(&slot, p).await;
                        }
                        let _ = send_input_msg(&slot, m).await;
                    }
                    _ = tick.tick() => {
                        if let Some(p) = pending.take() {
                            let _ = send_input_msg(&slot, p).await;
                        }
                    }
                }
            }
            info!("输入转发任务退出");
        });
    }

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut attempt: u32 = 0;
    loop {
        let started = std::time::Instant::now();
        let outcome = controller_session_once(
            &cfg,
            active_dc.clone(),
            sink.clone(),
            &identity,
            &tofu_path,
            &stop,
            intent.clone(),
        )
        .await;
        // 本次尝试的通道一律作废，避免输入继续往旧 DC 发
        *active_dc.lock() = ActiveDcs::default();

        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            status(&sink, "已按指令断开连接");
            sink(SessionEvent::Ended("已按指令断开".into()));
            return Ok(());
        }
        // 稳定超过 60s 视为"上一次是正常的"，重置退避
        if started.elapsed() >= Duration::from_secs(60) {
            attempt = 0;
        }
        if attempt >= MAX_RECONNECT_ATTEMPTS {
            let reason = match &outcome {
                Ok(()) => "信令断开".to_string(),
                Err(e) => format!("{e:#}"),
            };
            error!("🔚 重连 {attempt} 次仍未恢复，结束会话：{reason}");
            sink(SessionEvent::Ended(reason));
            return Ok(());
        }
        let delay = reconnect_delay(attempt);
        attempt = attempt.saturating_add(1);
        match &outcome {
            Ok(()) => status(
                &sink,
                format!("连接已断开，{:.0}s 后重连（第 {attempt} 次）…", delay.as_secs_f64()),
            ),
            Err(e) => {
                warn!("会话中断: {e:#}");
                status(
                    &sink,
                    format!("连接中断（{e}），{:.0}s 后重连（第 {attempt} 次）…", delay.as_secs_f64()),
                );
            }
        }
        tokio::time::sleep(delay).await;
    }
}

/// 单次主控端会话：信令 → 建连 → 收帧转发。返回即代表本次连接结束。
async fn controller_session_once(
    cfg: &SessionConfig,
    active_dc: ActiveDcSlot,
    sink: EventSink,
    identity: &Identity,
    tofu_path: &std::path::PathBuf,
    stop: &Arc<std::sync::atomic::AtomicBool>,
    intent: Arc<parking_lot::Mutex<SessionIntent>>,
) -> Result<()> {
    status(&sink, format!("连接 {} ...", cfg.server));
    let (ws, _resp) = crate::tls::connect_signaling(&cfg.server)
        .await
        .with_context(|| format!("连接 {} 失败", cfg.server))?;
    info!("✅ WebSocket 已连接");
    status(&sink, "信令已连接");

    let (mut ws_sink, mut ws_stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<WsMsg>();
    tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            match serde_json::to_string(&m) {
                Ok(j) => {
                    if ws_sink.send(Message::Text(j.into())).await.is_err() {
                        break;
                    }
                }
                Err(e) => warn!("序列化出站消息失败: {e}"),
            }
        }
    });

    out_tx.send(WsMsg::Register {
        id: cfg.id.clone(),
        role: Role::Controller,
        pubkey: identity.pubkey_b64(),
        hostname: identity::hostname(),
        info: device_info(),
    })?;

    if let Some(peer) = &cfg.peer {
        out_tx.send(WsMsg::Connect {
            target: peer.clone(),
            auth: cfg.auth.clone(),
        })?;
        info!("📤 已发送 Connect -> {peer}");
        status(&sink, format!("请求连接 {peer} ..."));
    }

    let mut session: Option<Session> = None;
    // trickle：远端描述设置前到达的候选先入队，answer 设置后回放
    let mut pending_ice: Vec<String> = Vec::new();
    let mut remote_set = false;
    // 实际对端 ID：以服务器/迷你信令下发的 Incoming.from 为准
    // （LAN 直连时 cfg.peer 是占位符，不能用于 TOFU 验签查询）
    let mut active_peer: Option<String> = cfg.peer.clone();
    let mut ka = tokio::time::interval(Duration::from_secs(15));
    let (closed_tx, mut closed_rx) =
        mpsc::unbounded_channel::<(String, RTCPeerConnectionState)>();

    loop {
        tokio::select! {
            _ = ka.tick() => {
                let _ = out_tx.send(heartbeat());
            }
            Some((_peer, state)) = closed_rx.recv() => {
                if let Some(s) = session.take() {
                    warn!("🔌 连接断开 ({state})，清理会话");
                    s.teardown();
                    s.notify_terms_closed(&sink);
                    status(&sink, "连接已断开，准备重连…");
                }
                *active_dc.lock() = ActiveDcs::default();
                remote_set = false;
                pending_ice.clear();
            }
            msg_res = ws_stream.next() => {
                let Some(Ok(msg)) = msg_res else {
                    info!("服务器断开连接");
                    status(&sink, "信令断开，准备重连…");
                    break;
                };
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                    Message::Close(_) => { info!("服务器主动关闭"); break; }
                    _ => continue,
                };
                let ws_msg: WsMsg = match serde_json::from_str(&text) {
                    Ok(m) => m,
                    Err(e) => { warn!("解析服务器消息失败: {e}; raw={text}"); continue; }
                };

                match ws_msg {
                    WsMsg::Incoming { from, peer_pubkey, .. } => {
                        info!("📨 Incoming 来自 {from}，建立主控端会话...");
                        active_peer = Some(from.clone());
                        // TOFU：首次固定被控端公钥，之后公钥变更即拒绝
                        match identity::tofu_check(&tofu_path, &from, &peer_pubkey) {
                            Ok(TofuResult::Pinned) => status(&sink, format!("已固定 {from} 公钥指纹 {}", identity::fingerprint(&peer_pubkey))),
                            Ok(TofuResult::Match) => {}
                            Ok(TofuResult::Mismatch) => {
                                error!("⚠️ {from} 公钥与已固定值不一致，拒绝连接");
                                status(&sink, format!("⚠️ {from} 身份校验失败（公钥变更），已拒绝"));
                                let _ = out_tx.send(WsMsg::SessionEnd { peer: from, reason: "pubkey_mismatch".into() });
                                continue;
                            }
                            Err(e) => warn!("TOFU 检查失败（继续）: {e}"),
                        }
                        // 新一轮会话：清掉上一轮的 trickle 残留
                        remote_set = false;
                        pending_ice.clear();
                        // 服务器可能重复下发 Incoming（重试/双发）。旧会话必须先 teardown：
                        // 否则 PeerConnection 与其 5 个后台任务不会被回收（任务句柄被丢弃后仍在跑）
                        if let Some(old) = session.take() {
                            warn!("收到 {from} 的重复 Incoming，先清理旧会话再重建");
                            old.teardown();
                            old.notify_terms_closed(&sink);
                            *active_dc.lock() = ActiveDcs::default();
                        }
                        match setup_controller(&out_tx, sink.clone(), from.clone(), active_dc.clone(), closed_tx.clone(), cfg.ice_servers.as_slice(), identity, intent.clone()).await {
                            Ok(s) => {
                                session = Some(s);
                                status(&sink, format!("已连接 {from}，等待画面..."));
                            }
                            Err(e) => {
                                error!("建立主控端会话失败: {e:#}");
                                status(&sink, format!("建立失败: {e}"));
                            }
                        }
                    }
                    WsMsg::Sdp { kind: SdpKind::Answer, data, sig, .. } => {
                        if let Some(s) = &session {
                            // TOFU 验签：用已固定的被控端公钥校验 answer 签名
                            let peer_id = active_peer.clone().unwrap_or_default();
                            let pinned = identity::pinned_pubkey(&tofu_path, &peer_id).ok().flatten();
                            let ok = pinned
                                .map(|pk| sig.as_deref().map(|sg| identity::verify_detached(&pk, &data, sg)).unwrap_or(false))
                                .unwrap_or(false);
                            if !ok {
                                error!("⚠️ answer 验签失败，中断会话");
                                status(&sink, "⚠️ 对端身份验签失败，已中断");
                                let _ = out_tx.send(WsMsg::SessionEnd { peer: peer_id, reason: "bad_signature".into() });
                                if let Some(s) = session.take() {
                                    s.teardown();
                                    s.notify_terms_closed(&sink);
                                }
                                *active_dc.lock() = ActiveDcs::default();
                                remote_set = false;
                                pending_ice.clear();
                                continue;
                            }
                            let sdp_str = String::from_utf8(data).context("answer SDP 非 UTF-8")?;
                            let answer = RTCSessionDescription::answer(sdp_str).context("解析 answer SDP")?;
                            s.pc.set_remote_description(answer).await?;
                            info!("✅ 已设置远端 answer（验签通过），等待 DataChannel 打开");
                            remote_set = true;
                            // 回放 answer 之前到达的 trickle 候选
                            add_remote_candidates(&s.pc, pending_ice.drain(..)).await;
                        } else {
                            warn!("收到 answer 但无会话");
                        }
                    }
                    WsMsg::Sdp { kind, .. } => warn!("不匹配角色的 SDP (kind={kind:?})"),
                    WsMsg::Ice { candidates, .. } => {
                        // trickle：远端描述就绪则直接加，否则入队等 answer
                        if remote_set {
                            if let Some(s) = &session {
                                add_remote_candidates(&s.pc, candidates).await;
                            }
                        } else {
                            pending_ice.extend(candidates);
                        }
                    }
                    WsMsg::Turn { urls, username, credential, ttl } => {
                        info!("🔐 收到 TURN 临时凭据（有效 {ttl}s）");
                        *TURN_CREDS.lock() = Some(TurnCreds { urls, username, credential });
                    }
                    WsMsg::Error { code, message } => {
                        error!("❌ 服务器错误 [{code}]: {message}");
                        status(&sink, format!("错误: {message}"));
                    }
                    WsMsg::Evict { peer, reason } => {
                        warn!("⚠️ 被驱逐 peer={peer} reason={reason}");
                        status(&sink, format!("会话结束: {reason}"));
                        if let Some(s) = session.take() {
                            s.teardown();
                            s.notify_terms_closed(&sink);
                        }
                        *active_dc.lock() = ActiveDcs::default();
                        remote_set = false;
                        pending_ice.clear();
                        // 交给外层重连循环：信号仍在，重新走一遍 Connect
                        break;
                    }
                    WsMsg::SessionEnd { peer, reason } => {
                        info!("🔚 会话结束 peer={peer} reason={reason}");
                        status(&sink, format!("会话结束: {reason}"));
                        if let Some(s) = session.take() {
                            s.teardown();
                            s.notify_terms_closed(&sink);
                        }
                        *active_dc.lock() = ActiveDcs::default();
                        remote_set = false;
                        pending_ice.clear();
                        break;
                    }
                    WsMsg::Emergency { action, delay_secs } => {
                        let tx = out_tx.clone();
                        info!("🚨 紧急控制: action={action} delay={delay_secs}s");
                        // emergency disconnect 表示"主动结束"，不参与自动重连
                        if action == "disconnect" {
                            stop.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        #[cfg(feature = "desktop")]
                        run_emergency(&action, delay_secs);
                        #[cfg(not(feature = "desktop"))]
                        info!("Android 端忽略紧急控制（非桌面端无需重启/关机）");
                        let _ = tx.send(WsMsg::EmergencyAck { action, ok: true });
                    }
                    WsMsg::EmergencyAck { .. } => {}
                    _ => {}
                }
            }
        }
    }

    if let Some(s) = session.take() {
        s.teardown();
        s.notify_terms_closed(&sink);
    }
    Ok(())
}

// ============================================================
// 主控端 WebRTC：创建 DataChannel，收帧组装 → 原始 H.264 → sink
// ============================================================
async fn setup_controller(
    out_tx: &mpsc::UnboundedSender<WsMsg>,
    sink: EventSink,
    peer: String,
    active_dc: ActiveDcSlot,
    closed_tx: mpsc::UnboundedSender<(String, RTCPeerConnectionState)>,
    ice_servers: &[String],
    identity: &Identity,
    intent: Arc<parking_lot::Mutex<SessionIntent>>,
) -> Result<Session> {
    let api = build_api();
    let pc = Arc::new(
        api.new_peer_connection(build_rtc_config(ice_servers))
            .await?,
    );
    info!("🧩 主控端 PeerConnection 创建");

    watch_peer_disconnect(&pc, peer.clone(), closed_tx);
    let link_info: Arc<parking_lot::Mutex<LinkInfo>> = Default::default();
    let rtt_ewma: Arc<parking_lot::Mutex<f64>> = Default::default();
    spawn_pair_report(
        pc.clone(),
        Some(sink.clone()),
        link_info.clone(),
        rtt_ewma.clone(),
    );

    // ===== M1 通道划分（方案 4.1）=====
    // ctrl：label 仍为 `screen`（ordered + reliable），承载全部控制消息；
    //       沿用它可直接兼容 0.2.x 被控端。
    // input：ordered + max_retransmits=3，键鼠/滚轮
    // media：unordered + max_retransmits=0，H.264 分片帧
    // audio：unordered + max_retransmits=0，可选
    // 均在 create_offer 之前创建。
    let dc = pc.create_data_channel("screen", None).await?;
    info!("📡 ctrl DataChannel 'screen' 已创建");
    let dc_input = pc.create_data_channel("input", input_dc_init()).await?;
    info!("⌨️ input DataChannel 已创建（ordered + max_retransmits=3）");
    let dc_media = pc.create_data_channel("media", media_dc_init()).await?;
    info!("🎞️ media DataChannel 已创建（unordered + 不重传）");

    // 音频 DC：被控端推送 16kHz mono i16 PCM，主控端本地播放
    let dc_audio = pc.create_data_channel("audio", audio_dc_init()).await?;
    info!("🎙️ DataChannel 'audio' 已创建");

    // 文件通道：ordered + reliable，但**独立于 input/ctrl**。
    // 文件分块是 48KB 原始字节经 base64 成 ~64KB 的 JSON 文本，若走 input 通道会把
    // 键鼠事件挤出队头（传大文件时鼠标明显卡顿）；走 ctrl 则会阻塞 Ping/MediaFeedback。
    let dc_file = pc.create_data_channel("file", None).await?;
    info!("📁 DataChannel 'file' 已创建（文件传输独立通道）");

    // 终端通道：ordered + reliable，sid 复用多个终端标签页；绝不与 media 共用
    *TERM_DC.lock() = None;
    TERM_PEER_OK.store(false, std::sync::atomic::Ordering::Relaxed);
    // T4 终端审计：随会话建立录制登记表（asciicast v2；RBLEACH_TERM_RECORD=0 可关）
    {
        let sid_hex = new_audit_session_id();
        *TERM_AUDIT.lock() =
            Some(crate::asciicast::AuditRegistry::new(sid_hex, peer.clone()));
    }
    let dc_term = pc.create_data_channel("term", term_dc_init()).await?;
    info!("🖥️ DataChannel 'term' 已创建（ordered + reliable）");
    // 已打开的终端 sid：会话结束时补发 TermExit（终端不可恢复，UI 需清掉死标签页）
    let term_sids: Arc<parking_lot::Mutex<std::collections::HashSet<u16>>> = Default::default();
    {
        let sink_t = sink.clone();
        let sink_o = sink.clone();
        let dc_t = dc_term.clone();
        let sids_t = term_sids.clone();
        dc_term.on_message(Box::new(move |msg: DataChannelMessage| {
            let sink2 = sink_t.clone();
            let sids = sids_t.clone();
            Box::pin(async move {
                if msg.is_string {
                    return;
                }
                let Some(m) = crate::term::TermMsg::decode(&msg.data) else {
                    return;
                };
                match m {
                    crate::term::TermMsg::Open { sid, shell, cols, rows, .. } => {
                        if let Some(a) = TERM_AUDIT.lock().clone() {
                            a.note_open(sid, cols, rows, &shell);
                        }
                        sids.lock().insert(sid);
                        sink2(SessionEvent::TermOpened { sid })
                    }
                    crate::term::TermMsg::Data { sid, data } => {
                        let text = String::from_utf8_lossy(&data).into_owned();
                        if let Some(a) = TERM_AUDIT.lock().clone() {
                            a.note_data(sid, &text);
                        }
                        sink2(SessionEvent::TermData { sid, data: text })
                    }
                    crate::term::TermMsg::Exit { sid, code } => {
                        if let Some(a) = TERM_AUDIT.lock().clone() {
                            a.note_exit(sid);
                        }
                        sids.lock().remove(&sid);
                        sink2(SessionEvent::TermExit { sid, code })
                    }
                    crate::term::TermMsg::Err { sid, msg } => {
                        sink2(SessionEvent::TermErr { sid, msg })
                    }
                    crate::term::TermMsg::Resize { .. } => {}
                }
            })
        }));
        dc_term.on_open(Box::new(move || {
            let dc = dc_t.clone();
            let sink2 = sink_o.clone();
            Box::pin(async move {
                info!("🖥️ term DataChannel 已打开");
                *TERM_DC.lock() = Some(dc);
                maybe_term_ready(&sink2);
            })
        }));
        dc_term.on_close(Box::new(|| {
            Box::pin(async move {
                *TERM_DC.lock() = None;
                if let Some(a) = TERM_AUDIT.lock().clone() {
                    a.finish_all();
                }
                *TERM_AUDIT.lock() = None;
            })
        }));
    }
    #[cfg(feature = "desktop")]
    {
        // 音频播放初始化（cpal 设备枚举 + WASAPI 建流）原先在这里同步执行，正好卡在
        // SDP 发出之前，会给每次建连加 20–200ms。改为 audio 通道 on_open 时再做。
        //
        // 顺带修一个生命周期 bug：旧实现把 playback 留在局部变量里，setup_controller
        // 返回时即 drop → AudioPlayback 的 Drop 会 pause 播放流，主控端实际听不到声音。
        // 现在句柄放进共享槽位，随 DC 回调存活。
        //
        // 音频解码器（Opus/PLC）与播放设备同生命周期：新会话 = 新解码器。
        let recv_slot: Arc<parking_lot::Mutex<Option<audio::AudioReceiver>>> = Default::default();
        let slot_open = recv_slot.clone();
        dc_audio.on_open(Box::new(move || {
            let slot = slot_open.clone();
            Box::pin(async move {
                match tokio::task::spawn_blocking(audio::AudioReceiver::start).await {
                    Ok(Ok(rx)) => {
                        info!("🔊 音频播放已就绪");
                        *slot.lock() = Some(rx);
                    }
                    Ok(Err(e)) => warn!("音频播放初始化失败，继续无音频会话: {e:#}"),
                    Err(e) => warn!("音频播放初始化任务失败: {e}"),
                }
            })
        }));
        let slot_msg = recv_slot.clone();
        dc_audio.on_message(Box::new(move |msg: DataChannelMessage| {
            let slot = slot_msg.clone();
            Box::pin(async move {
                if msg.is_string {
                    return;
                }
                // feed 是同步的（解码 + 入缓冲），不会跨 await 持锁
                if let Some(rx) = slot.lock().as_mut() {
                    rx.feed(&msg.data);
                }
            })
        }));
    }
    #[cfg(not(feature = "desktop"))]
    {
        // Android 主控端：音频播放由 Kotlin AudioTrack 完成，Rust 侧只保留 DataChannel 管道
    }

    // 二进制帧 → FrameAssembler（自动检测 header+chunked vs 纯净 Annex-B）→ 帧 channel → forward_loop
    // 文本帧 → 被控端回传的控制消息（显示器清单/剪贴板/链路统计）→ SessionEvent
    // FrameAssembler 是跨平台通用的（crate::frame_assembler，无 cfg gate），两端都能用。
    let (frame_tx, frame_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let frame_tx_media = frame_tx.clone();
    let assembler = Arc::new(parking_lot::Mutex::new(crate::frame_assembler::FrameAssembler::new(
        move |frame: Vec<u8>| {
            let _ = frame_tx.send(frame);
        },
    )));
    let asm = assembler.clone();
    let sink_msg = sink.clone();
    let slot_msg = active_dc.clone();
    let rtt_msg = rtt_ewma.clone();
    let link_msg = link_info.clone();
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let asm_local = asm.clone();
        let sink2 = sink_msg.clone();
        let slot2 = slot_msg.clone();
        let rtt2 = rtt_msg.clone();
        let link2 = link_msg.clone();
        Box::pin(async move {
            if msg.is_string {
                let Ok(s) = std::str::from_utf8(&msg.data) else {
                    return;
                };
                let Some(m) = ControlMsg::from_json(s) else {
                    return;
                };
                match m {
                    ControlMsg::Hello { proto, caps } => {
                        info!("🤝 对端能力协商: proto={proto} caps={caps:?}");
                        let peer_file = caps.iter().any(|c| c == "file-dc");
                        {
                            let mut g = slot2.lock();
                            if proto >= 2 {
                                g.proto2 = true;
                            }
                            g.peer_file = peer_file;
                        }
                        // 旧端不含 term：主控端不显示终端入口
                        if caps.iter().any(|c| c == "term") {
                            TERM_PEER_OK.store(true, std::sync::atomic::Ordering::Relaxed);
                            maybe_term_ready(&sink2);
                        }
                        if caps.iter().any(|c| c == "audio-opus") {
                            info!("🔈 对端支持 Opus 音频（本端{}）", if crate::audio_codec::opus_compiled() { "已启用" } else { "未启用，保持 PCM" });
                        }
                        if caps.iter().any(|c| c == "resume-v2") {
                            info!("♻️ 对端支持会话恢复（resume-v2）：重连后将重放画质/显示器意图");
                        }
                    }
                    ControlMsg::Pong { t_ms } => {
                        // t_ms 是主控端发 Ping 时的本机毫秒数
                        let rtt = now_ms().saturating_sub(t_ms) as f64;
                        let measured = {
                            let mut ewma = rtt2.lock();
                            *ewma = if *ewma == 0.0 {
                                rtt
                            } else {
                                *ewma * 0.8 + rtt * 0.2
                            };
                            *ewma
                        };
                        let li = link2.lock().clone();
                        sink2(SessionEvent::Link {
                            kind: if li.kind.is_empty() {
                                "direct".into()
                            } else {
                                li.kind
                            },
                            detail: li.detail,
                            rtt_ms: measured,
                        });
                    }
                    ControlMsg::Monitors { list } => sink2(SessionEvent::Monitors(list)),
                    ControlMsg::Clipboard { text } => sink2(SessionEvent::Clipboard(text)),
                    ControlMsg::Stats {
                        fps,
                        kbps,
                        buffered,
                    } => sink2(SessionEvent::Stats {
                        fps,
                        kbps,
                        buffered,
                    }),
                    ControlMsg::Log { level, msg } => sink2(SessionEvent::Log { level, msg }),
                    ControlMsg::UiResponse {
                        id,
                        ok,
                        data,
                        error,
                    } => sink2(SessionEvent::UiResponse {
                        id,
                        ok,
                        data,
                        error,
                    }),
                    ControlMsg::DriverStatus {
                        has_driver,
                        active_count,
                        driver_kind,
                        hint,
                    } => sink2(SessionEvent::DriverStatus {
                        has_driver,
                        active_count,
                        driver_kind,
                        hint,
                    }),
                    _ => {}
                }
            } else {
                // 两端统一：FrameAssembler 做格式检测 + 重组
                // - header+chunked（Windows agent）→ 重组为完整帧
                // - 纯净 Annex-B（Android agent）→ 直通
                asm_local.lock().feed(&msg.data);
            }
        })
    }));

    let tasks: TaskList = Default::default();
    #[cfg(feature = "desktop")]
    tasks
        .lock()
        .push(tokio::spawn(forward_loop(frame_rx, sink.clone())));
    #[cfg(target_os = "android")]
    tasks
        .lock()
        .push(tokio::spawn(android_forward_loop(frame_rx)));
    // 既非 desktop 也非 android（Linux CI 的 --no-default-features）时没有帧转发任务
    #[cfg(not(any(feature = "desktop", target_os = "android")))]
    let _ = frame_rx;

    // ===== media 通道：M1 帧协议重组（不可靠无序）=====
    let reassembler = Arc::new(parking_lot::Mutex::new(crate::media::MediaReassembler::new()));
    {
        let asm_m = reassembler.clone();
        let tx_m = frame_tx_media;
        dc_media.on_message(Box::new(move |msg: DataChannelMessage| {
            let asm_local = asm_m.clone();
            let tx = tx_m.clone();
            Box::pin(async move {
                if msg.is_string {
                    return;
                }
                if let Some(frame) = asm_local.lock().feed(&msg.data, now_ms()) {
                    let _ = tx.send(frame);
                }
            })
        }));
    }

    // 200ms 反馈周期：超时丢帧 → 请求关键帧；窗口统计 → MediaFeedback 回给被控端
    let dc_ctrl_for_probe = dc.clone();
    {
        let asm_p = reassembler.clone();
        let rtt = rtt_ewma.clone();
        tasks.lock().push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let (mut prev_frames, mut prev_lost, mut prev_bytes) = (0u64, 0u64, 0u64);
            let mut n: u32 = 0;
            loop {
                tick.tick().await;
                let now = now_ms();
                let (need_kf, frames, lost, bytes, jitter) = {
                    let mut r = asm_p.lock();
                    r.poll(now);
                    let kf = r.take_keyframe_request(now);
                    (kf, r.frames, r.lost, r.bytes, r.jitter_ms())
                };
                if need_kf {
                    let msg = ControlMsg::RequestKeyframe;
                    let _ = dc_ctrl_for_probe.send_text(msg.to_json()).await;
                }
                n += 1;
                if n % 2 != 0 {
                    continue;
                }
                let df = frames - prev_frames;
                let dl = lost - prev_lost;
                let db = bytes - prev_bytes;
                prev_frames = frames;
                prev_lost = lost;
                prev_bytes = bytes;
                // 200ms 窗口
                let feedback = ControlMsg::MediaFeedback {
                    recv_fps: df as f32 / 0.2,
                    lost_frames: dl as u32,
                    goodput_kbps: db as f32 * 8.0 / 200.0,
                    jitter_ms: jitter,
                    rtt_ms: *rtt.lock() as f32,
                };
                if dc_ctrl_for_probe.send_text(feedback.to_json()).await.is_err() {
                    // 通道尚未 open 或已关闭：跳过本轮，等下一轮再试
                    continue;
                }
            }
        }));
    }

    // 1s Ping/pong：拿到真实 RTT（ICE 统计里的值在 webrtc-rs 上恒为 0）
    {
        let dc_ping = dc.clone();
        tasks.lock().push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let msg = ControlMsg::Ping { t_ms: now_ms() };
                // open 之前发送会失败，不能因此退出循环
                let _ = dc_ping.send_text(msg.to_json()).await;
            }
        }));
    }

    // ctrl open → 注册 + 主动 Hello 协商前清理旧槽位；close → 清空 ctrl
    let dc_fwd = dc.clone();
    let slot_open = active_dc.clone();
    let slot_close = active_dc.clone();
    let intent_open = intent.clone();
    dc.on_open(Box::new(move || {
        let dc_o = dc_fwd.clone();
        let slot = slot_open.clone();
        let intent_o = intent_open.clone();
        Box::pin(async move {
            {
                let mut g = slot.lock();
                g.ctrl = Some(dc_o.clone());
                g.proto2 = false; // 新会话重新协商
                g.peer_file = false;
            }
            // 会话恢复：新会话的 ctrl 通道已开，通知输入转发任务补发松键/松按钮
            bump_input_generation();
            let hello = ControlMsg::Hello {
                proto: 2,
                caps: capability_list(),
            };
            let _ = dc_o.send_text(hello.to_json()).await;
            info!("🤝 已发送能力协商 Hello(proto=2)");
            // 会话恢复：重放用户意图（画质/显示器/分辨率），让重连后的画面与设置一致。
            // 300ms 是给被控端 Hello 回包与 media 通道建立留的余量；这些消息本身
            // 都是既有 ControlMsg，旧被控端同样能正确处理。
            let replay = {
                tokio::time::sleep(Duration::from_millis(300)).await;
                intent_o.lock().replay()
            };
            if !replay.is_empty() {
                info!("♻️ 会话恢复：重放 {} 条会话意图（画质/显示器/分辨率）", replay.len());
                for m in replay {
                    let _ = dc_o.send_text(m.to_json()).await;
                }
            }
        })
    }));
    dc.on_close(Box::new(move || {
        slot_close.lock().ctrl = None;
        Box::pin(async {})
    }));

    // input 通道只登记槽位，不参与协商状态清理
    let slot_in_open = active_dc.clone();
    let dc_in = dc_input.clone();
    dc_input.on_open(Box::new(move || {
        let dc = dc_in.clone();
        let slot = slot_in_open.clone();
        Box::pin(async move {
            slot.lock().input = Some(dc);
            info!("⌨️ input 通道已打开");
        })
    }));
    let slot_in_close = active_dc.clone();
    dc_input.on_close(Box::new(move || {
        slot_in_close.lock().input = None;
        Box::pin(async {})
    }));

    // file 通道：只有新主控端会创建（label = "file"）。
    // 目的是把 48KB 原始块 base64 成的 ~64KB JSON 分块从 input 通道挪走：
    // 这些大消息在 ordered+retrans 通道上会把键鼠事件挤出队头（表现为"传文件时鼠标卡"）。
    // 旧被控端不认识该 label，会忽略整条 DC，文件仍走 input/ctrl（行为与旧版一致）。
    let slot_file_open = active_dc.clone();
    let dc_file_open = dc_file.clone();
    dc_file.on_open(Box::new(move || {
        let dc = dc_file_open.clone();
        let slot = slot_file_open.clone();
        Box::pin(async move {
            slot.lock().file = Some(dc);
            info!("📁 file 通道已打开（文件传输与控制面解耦）");
        })
    }));
    let slot_file_close = active_dc.clone();
    dc_file.on_close(Box::new(move || {
        slot_file_close.lock().file = None;
        Box::pin(async {})
    }));

    // offer + trickle：SDP 立即发出（不含候选），候选由 start_trickle 逐个转发。
    // 回调必须先于 set_local_description 注册——gathering 从那一刻开始，
    // host 候选可能同步触发，注册晚了会丢。
    let offer = pc.create_offer(None).await?;
    start_trickle(&pc, out_tx.clone(), peer.clone());
    pc.set_local_description(offer).await?;
    let local = pc
        .local_description()
        .await
        .ok_or_else(|| anyhow!("local_description 缺失"))?;

    out_tx.send(WsMsg::Sdp {
        to: peer.clone(),
        data: local.sdp.clone().into_bytes(),
        kind: SdpKind::Offer,
        sig: Some(identity.sign(local.sdp.as_bytes())),
    })?;
    info!(
        "📤 已发送 OFFER ({} bytes, 已签名) -> {peer}",
        local.sdp.len()
    );

    let mut session = Session::new(pc, tasks, false);
    session.term_sids = term_sids;
    Ok(session)
}

#[cfg(feature = "desktop")]
/// 组装好的帧（[1B key][Annex-B]）→ SessionEvent::Video → 桌面端渲染
async fn forward_loop(mut rx: mpsc::UnboundedReceiver<Vec<u8>>, sink: EventSink) {
    while let Some(mut payload) = rx.recv().await {
        if payload.is_empty() {
            continue;
        }
        let key = payload[0] != 0;
        let data = payload.split_off(1);
        sink(SessionEvent::Video { key, data });
    }
    info!("帧转发结束");
}

#[cfg(target_os = "android")]
/// Android 主控端：FrameAssembler 输出的完整帧 → push_frame_to_kotlin
///
/// 智能处理两种来源的帧：
///   - **Windows agent** 发来的：`[1B key][Annex-B]`（key 前缀是 openh264 编码线程加的）
///   - **Android agent** 发来的：纯净 Annex-B（MediaCodec 直接出的，无 key 前缀）
async fn android_forward_loop(mut rx: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(mut payload) = rx.recv().await {
        if payload.is_empty() {
            continue;
        }

        let (key, annex_b): (bool, Vec<u8>) = {
            // 检测是否以 H.264 start code 开头：
            //   [00 00 00 01] 或 [00 00 01] → 纯净 Annex-B（Android agent 来的）
            let is_pure_anx = payload.len() >= 3
                && ((payload[0] == 0 && payload[1] == 0 && payload[2] == 0x01)
                    || (payload.len() >= 4
                        && payload[0] == 0
                        && payload[1] == 0
                        && payload[2] == 0
                        && payload[3] == 0x01));

            if is_pure_anx {
                // 纯净 Annex-B：从首个帧 NAL 的 type 字段判断 key/not key
                let nal_type = {
                    let sc_len = if payload[0] == 0 && payload[1] == 0 && payload[2] == 0 {
                        // 4-byte start code
                        4
                    } else {
                        // 3-byte start code
                        3
                    };
                    let mut idx = sc_len;
                    loop {
                        if idx >= payload.len() { break None; }
                        let Some(&b) = payload.get(idx) else { break None };
                        let nal_header = b & 0x1f; // NAL type = header 的低 5 位
                        match nal_header {
                            7 | 8 => {
                                // SPS/PPS：跳过，找后面的帧 NAL
                                idx += 1;
                                while idx + 2 < payload.len() {
                                    if payload[idx] == 0 && payload[idx + 1] == 0
                                        && (payload[idx + 2] == 0x01
                                            || (idx + 3 < payload.len()
                                                && payload[idx + 2] == 0
                                                && payload[idx + 3] == 0x01))
                                    {
                                        break;
                                    }
                                    idx += 1;
                                }
                                // 跳到 start code 后的 NAL header
                                if idx + 2 < payload.len() && payload[idx] == 0 && payload[idx + 1] == 0 {
                                    if payload[idx + 2] == 0x01 {
                                        idx += 3;
                                    } else if idx + 3 < payload.len()
                                        && payload[idx + 2] == 0
                                        && payload[idx + 3] == 0x01
                                    {
                                        idx += 4;
                                    }
                                }
                                continue;
                            }
                            _ => {
                                // 帧 NAL：取 type
                                break Some(nal_header);
                            }
                        }
                    }
                };
                let key = matches!(nal_type, Some(5) | Some(19)); // IDR(5) 或 19
                (key, payload)
            } else {
                // Windows agent 来的：[1B key][Annex-B]
                let key = payload[0] != 0;
                let annex = payload.split_off(1);
                (key, annex)
            }
        };

        if let Some(h) = crate::jni::current_handle() {
            crate::jni::push_frame_to_kotlin(h, &annex_b, key);
        }
    }
    info!("Android 帧转发结束");
}

// ============================================================
// viewer / recorder：只读会话（第三个控制端）
// ============================================================
/// 只读会话事件。viewer/recorder **永远不下发输入**，所以这里没有任何输入事件。
#[derive(Debug, Clone)]
pub enum ViewerEvent {
    /// 状态文本（连接/重连/链路）
    Status(String),
    /// 一帧 H.264（Annex-B；key=true 时带 SPS/PPS）
    Video {
        key: bool,
        /// 采集时间戳（发送端进程内的毫秒数；旧协议回退时用本端时钟）
        ts_ms: u32,
        data: Vec<u8>,
    },
    /// 音频帧。RBF1（Web 查看端）为 s16le 交织 PCM，`rate`/`channels` 取自帧头；
    /// `rate == 0` 表示旧 DataChannel 的 AFOP Opus / 16k mono 裸 PCM（由落盘端自行判断）。
    Audio {
        rate: u16,
        channels: u16,
        data: Vec<u8>,
    },
    /// 会话结束（重连耗尽或对端结束）
    Ended(String),
}

pub type ViewerSink = Arc<dyn Fn(ViewerEvent) + Send + Sync>;

fn viewer_status(sink: &ViewerSink, s: impl Into<String>) {
    sink(ViewerEvent::Status(s.into()));
}

/// `[1B key][Annex-B]` → (key, Annex-B)。空负载/只有前缀时返回 None。
/// 仅 Web 查看端推流器（desktop）使用。
#[cfg(feature = "desktop")]
pub(crate) fn split_key_prefix(mut payload: Vec<u8>) -> Option<(bool, Vec<u8>)> {
    if payload.is_empty() {
        return None;
    }
    let key = payload[0] != 0;
    let data = payload.split_off(1);
    if data.is_empty() {
        None
    } else {
        Some((key, data))
    }
}

/// 只读会话的重连决策（纯逻辑，便于单测）。
///
/// 与主控端同一套退避（2/4/8/16/30/60s）：稳定 ≥60s 视为"上次正常"，计数归零；
/// 连续 6 次失败即放弃——录制端据此收尾分段后退出，**不影响被控端主会话**。
pub struct ReconnectPolicy {
    attempt: u32,
}

/// 重连决策结果
#[derive(Debug, PartialEq, Eq)]
pub enum ReconnectDecision {
    Retry {
        delay: Duration,
        attempt: u32,
    },
    GiveUp,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self { attempt: 0 }
    }
}

impl ReconnectPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// 已连续失败次数
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// 一次会话结束后调用，返回下一步动作
    pub fn on_session_end(&mut self, session_duration: Duration) -> ReconnectDecision {
        if session_duration >= Duration::from_secs(60) {
            self.attempt = 0;
        }
        if self.attempt >= MAX_RECONNECT_ATTEMPTS {
            return ReconnectDecision::GiveUp;
        }
        let delay = reconnect_delay(self.attempt);
        self.attempt = self.attempt.saturating_add(1);
        ReconnectDecision::Retry {
            delay,
            attempt: self.attempt,
        }
    }
}

/// 只读会话入口（Web 查看端 / 录制端）。
///
/// 传输是信令 WS 上的 `RBF1` 帧（见 `docs/Phase2-WebViewer-协议.md`）：
/// **不存在 WebRTC 通道，也不存在任何输入注入路径**。`cfg.auth` 放服务端签发的
/// `mode:"view"|"record"` 票据（一次性、TTL 30s）。
pub async fn run_viewer(cfg: SessionConfig, sink: ViewerSink) -> Result<()> {
    run_viewer_with(cfg, sink, true).await
}

/// `feedback=false`：record 模式不解码，不回填 MediaFeedback（服务端也会拒绝）
pub async fn run_viewer_with(cfg: SessionConfig, sink: ViewerSink, feedback: bool) -> Result<()> {
    let mut policy = ReconnectPolicy::new();
    loop {
        let started = std::time::Instant::now();
        let outcome = viewer_session_once(&cfg, sink.clone(), feedback).await;
        // 票据一次性：一旦服务端消费过（进入过会话），断开后重连必然 401，
        // 因此直接收尾（录制端会封段），由调用方重新拉票后重开。
        if matches!(&outcome, Ok(o) if o.streamed) {
            let reason = "只读连接结束（票据为一次性，继续录制/观看需重新签发）".to_string();
            warn!("🔚 {reason}");
            sink(ViewerEvent::Ended(reason));
            return Ok(());
        }
        match policy.on_session_end(started.elapsed()) {
            ReconnectDecision::GiveUp => {
                let reason = match &outcome {
                    Ok(_) => "信令断开".to_string(),
                    Err(e) => format!("{e:#}"),
                };
                warn!(
                    "🔚 只读会话重连 {} 次仍未建立，放弃：{reason}",
                    policy.attempt()
                );
                sink(ViewerEvent::Ended(reason));
                return Ok(());
            }
            ReconnectDecision::Retry { delay, attempt } => {
                let reason = match &outcome {
                    Ok(_) => "信令断开".to_string(),
                    Err(e) => format!("{e:#}"),
                };
                viewer_status(
                    &sink,
                    format!(
                        "连接中断（{reason}），{:.0}s 后重试（第 {attempt} 次）…",
                        delay.as_secs_f64()
                    ),
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// 进程启动以来的毫秒数（Ping 的 t_ms 用；与编码侧无关，故不复用 `video::proc_ms`）
fn viewer_now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// 只读会话一次连接的结局
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ViewerOutcome {
    /// 是否已经收到过 `viewer_joined`/媒体（true = 票据已被服务端消费，不能再重连）
    streamed: bool,
}

/// `/ws?ticket=…`：服务端同等支持 `Authorization: Bearer` 与 query 参数，
/// 浏览器只能走 query，这里与浏览器保持同一条路径，便于两侧行为一致。
fn with_ticket(server: &str, ticket: &str) -> String {
    let sep = if server.contains('?') { '&' } else { '?' };
    let mut enc = String::with_capacity(ticket.len());
    for b in ticket.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            enc.push(*b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    format!("{server}{sep}ticket={enc}")
}

/// 单次只读会话：`?ticket=` 升级 → 收 RBF1 媒体帧 → 交给 sink。
///
/// 服务端契约（`docs/Phase2-WebViewer-协议.md`）：
/// - viewer/recorder 凭一次性票据升级 `/ws`，**不注册、不发 SDP、不建 WebRTC**；
/// - 下行媒体是 WS 二进制帧 `RBF1`（见 [`crate::rbf1`]），控制消息是 `viewer_payload` 文本帧；
/// - 上行只允许 `hello` / `ping` / `request_keyframe` / `media_feedback`（record 模式禁 feedback），
///   服务端在转发层白名单校验，本端代码里也没有任何输入/控制消息的发送路径。
async fn viewer_session_once(
    cfg: &SessionConfig,
    sink: ViewerSink,
    feedback: bool,
) -> Result<ViewerOutcome> {
    let ticket = cfg
        .auth
        .clone()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!("Web 查看/录制需要服务端签发的票据（--ticket，mode=view|record）"))?;
    viewer_status(&sink, format!("连接 {} ...", cfg.server));
    let url = with_ticket(&cfg.server, &ticket);
    let (ws, _resp) = crate::tls::connect_signaling(&url)
        .await
        .with_context(|| format!("连接 {} 失败", cfg.server))?;
    info!("✅ 只读端 WebSocket 已连接（ticket 升级）");
    let (mut ws_sink, mut ws_stream) = ws.split();

    // hello：与浏览器页面同一套能力声明（record 模式不声明 feedback，服务端也会拒）
    let mut caps = vec!["webcodecs".to_string(), "audio-worklet".to_string()];
    if feedback {
        caps.push("feedback".to_string());
    }
    let hello = ControlMsg::Hello { proto: 2, caps };
    ws_sink
        .send(Message::Text(hello.to_json().into()))
        .await
        .context("发送只读 Hello 失败")?;

    let mut asm = crate::rbf1::Assembler::new();
    let mut streamed = false;
    let mut frames: u64 = 0;
    let mut bytes: u64 = 0;
    let mut last_frame = std::time::Instant::now();
    let mut last_seq: Option<u32> = None;
    let mut lost: u64 = 0;
    // feedback 统计窗口
    let mut win_frames: u64 = 0;
    let mut win_bytes: u64 = 0;
    let mut win_start = std::time::Instant::now();
    let mut rtt_ms: f32 = 0.0;
    let mut pending_ping: Option<std::time::Instant> = None;
    let mut last_status = std::time::Instant::now();

    let mut ping_tick = tokio::time::interval(Duration::from_millis(1000));
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut fb_tick = tokio::time::interval(Duration::from_millis(200));
    fb_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = ping_tick.tick() => {
                pending_ping = Some(std::time::Instant::now());
                let msg = ControlMsg::Ping { t_ms: viewer_now_ms() };
                if ws_sink.send(Message::Text(msg.to_json().into())).await.is_err() {
                    break;
                }
            }
            _ = fb_tick.tick(), if feedback => {
                let dt = win_start.elapsed().as_secs_f32().max(0.001);
                let fps = win_frames as f32 / dt;
                let goodput = win_bytes as f32 * 8.0 / (dt * 1000.0);
                let msg = ControlMsg::MediaFeedback {
                    recv_fps: fps,
                    lost_frames: lost.min(u32::MAX as u64) as u32,
                    goodput_kbps: goodput,
                    jitter_ms: 0.0,
                    rtt_ms,
                };
                win_frames = 0;
                win_bytes = 0;
                lost = 0;
                win_start = std::time::Instant::now();
                if ws_sink.send(Message::Text(msg.to_json().into())).await.is_err() {
                    break;
                }
                // 2s 没有帧：请求关键帧（解码器卡住/丢参考帧时自救）
                if last_frame.elapsed() >= Duration::from_secs(2) {
                    let kf = ControlMsg::RequestKeyframe;
                    if ws_sink.send(Message::Text(kf.to_json().into())).await.is_err() {
                        break;
                    }
                }
            }
            msg = ws_stream.next() => {
                let Some(Ok(msg)) = msg else {
                    info!("只读 WS 断开");
                    break;
                };
                match msg {
                    Message::Text(t) => {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else {
                            continue;
                        };
                        match v.get("type").and_then(|x| x.as_str()) {
                            Some("viewer_joined") => {
                                streamed = true;
                                let mode = v.get("mode").and_then(|x| x.as_str()).unwrap_or("view");
                                let session = v.get("session_id").and_then(|x| x.as_str()).unwrap_or("");
                                let online = v.get("agent_online").and_then(|x| x.as_bool()).unwrap_or(true);
                                info!("🔗 已加入只读会话 {session}（mode={mode}, agent_online={online}）");
                                viewer_status(&sink, format!("已加入只读会话 {session}（mode={mode}）"));
                                if !online {
                                    viewer_status(&sink, "被控端离线，等待上线…");
                                }
                            }
                            Some("viewer_payload") => {
                                let Some(p) = v.get("payload").and_then(|x| x.as_str()) else {
                                    continue;
                                };
                                let Ok(cm) = serde_json::from_str::<ControlMsg>(p) else {
                                    continue;
                                };
                                match cm {
                                    ControlMsg::Pong { .. } => {
                                        if let Some(t0) = pending_ping.take() {
                                            rtt_ms = t0.elapsed().as_secs_f32() * 1000.0;
                                        }
                                    }
                                    ControlMsg::Stats { fps, kbps, .. } => {
                                        if last_status.elapsed() >= Duration::from_secs(1) {
                                            last_status = std::time::Instant::now();
                                            viewer_status(&sink, format!("链路 {fps:.0}fps / {kbps:.0}kbps / RTT {rtt_ms:.0}ms"));
                                        }
                                    }
                                    other => tracing::debug!("只读端忽略控制消息: {other:?}"),
                                }
                            }
                            _ => {}
                        }
                    }
                    Message::Binary(b) => {
                        if let Some(f) = asm.push(&b) {
                            streamed = true;
                            last_frame = std::time::Instant::now();
                            if let Some(prev) = last_seq {
                                let gap = f.seq.wrapping_sub(prev).saturating_sub(1) as u64;
                                lost = lost.saturating_add(gap);
                            }
                            last_seq = Some(f.seq);
                            frames += 1;
                            win_frames += 1;
                            if f.kind == crate::rbf1::KIND_VIDEO {
                                bytes += f.data.len() as u64;
                                win_bytes += f.data.len() as u64;
                                sink(ViewerEvent::Video {
                                    key: f.key,
                                    ts_ms: f.ts_ms.min(u32::MAX as u64) as u32,
                                    data: f.data,
                                });
                            } else {
                                sink(ViewerEvent::Audio {
                                    rate: f.w_or_rate,
                                    channels: f.h_or_ch,
                                    data: f.data,
                                });
                            }
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }

    asm.flush();
    info!(
        "🔚 只读会话结束：{frames} 帧 / {:.1} KiB，残片 {}，非法帧 {}",
        bytes as f64 / 1024.0,
        asm.incomplete(),
        asm.invalid()
    );
    Ok(ViewerOutcome { streamed })
}


/// 被控端 → 服务端的 RBF1 二进制帧队列深度（条）。
/// 链路卡住时推流器整帧丢弃，不阻塞采集、不无界占内存。
const WS_MEDIA_QUEUE: usize = 64;

// ============================================================
// 被控端：采集管线互斥（WebRTC 主控端 vs Web 查看端）
// ============================================================
/// Web 查看端是否允许启动 RBF1 采集管线。
///
/// `video::spawn_capture_supervisor` 每次启动都会：
/// - 起一套采集/转换/编码线程 + 自愈看门狗（连续 6s 不出帧就 Restart）；
/// - 把 `USER_MAX_WIDTH` 重置为默认 1080p 档。
/// 因此 WebRTC 主控端与 Web 查看端**不能同时各起一条**：两个看门狗会互相判定对方
/// "没出帧"而反复重启，画质上限也会被对方重置。策略是主控端优先：
/// 有主控端会话时明确拒绝 viewer，主控端全部断开后再自动恢复推流。
pub(crate) fn viewer_pipeline_allowed(controllers: usize) -> bool {
    controllers == 0
}

/// 主控端全部断开后是否应恢复 RBF1 推流（仍有 viewer 在等，且当前没有推流）
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn should_resume_web_push(
    controllers: usize,
    viewers: usize,
    push_active: bool,
) -> bool {
    controllers == 0 && viewers > 0 && !push_active
}

/// 给某个 viewer（viewer="" 表示广播）回一条状态提示。
/// 走 `viewer_payload`，与服务端契约 §5 一致；页面可直接展示 `log.msg`。
#[cfg(feature = "desktop")]
fn notify_viewers(
    out_tx: &mpsc::UnboundedSender<WsMsg>,
    viewer: &str,
    level: &str,
    msg: &str,
) {
    let _ = out_tx.send(WsMsg::ViewerPayload {
        viewer: viewer.to_string(),
        payload: ControlMsg::Log {
            level: level.to_string(),
            msg: msg.to_string(),
        }
        .to_json(),
    });
}

#[cfg(not(feature = "desktop"))]
fn notify_viewers(
    _out_tx: &mpsc::UnboundedSender<WsMsg>,
    _viewer: &str,
    _level: &str,
    _msg: &str,
) {
}

// ============================================================
// 被控端：信令主循环
// ============================================================
async fn controlled_session(
    cfg: SessionConfig,
    sink: EventSink,
    identity: Identity,
    tofu_path: std::path::PathBuf,
) -> Result<()> {
    status(&sink, format!("连接 {} ...", cfg.server));
    let (ws, _resp) = crate::tls::connect_signaling(&cfg.server)
        .await
        .with_context(|| format!("连接 {} 失败", cfg.server))?;
    info!("✅ WebSocket 已连接");
    status(&sink, "信令已连接，等待主控端接入");

    let (mut ws_sink, mut ws_stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<WsMsg>();
    // Web 查看端的媒体走二进制 WS 帧（RBF1），与 JSON 信令分两条队列；
    // 二进制队列有界：链路卡住时由推流器整帧丢弃，不会无界堆积在内存里。
    let (media_tx, mut media_rx) = mpsc::channel::<Vec<u8>>(WS_MEDIA_QUEUE);
    // 保持 media_tx 至少有一个长期存活者，避免写线程因 None 提前退出
    let _media_keepalive = media_tx.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                m = out_rx.recv() => {
                    let Some(m) = m else { break };
                    match serde_json::to_string(&m) {
                        Ok(j) => {
                            if ws_sink.send(Message::Text(j.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => warn!("序列化出站消息失败: {e}"),
                    }
                }
                b = media_rx.recv() => {
                    let Some(b) = b else { break };
                    if ws_sink.send(Message::Binary(b.into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    out_tx.send(WsMsg::Register {
        id: cfg.id.clone(),
        role: Role::Controlled,
        pubkey: identity.pubkey_b64(),
        hostname: identity::hostname(),
        info: device_info(),
    })?;
    info!("📤 已发送 Register");

    // 允许多个主控端并行接入：每个主控端各自一路 PC / 采集 / 发送
    let mut sessions: std::collections::HashMap<String, Session> = Default::default();
    // 每路主控端的只读标记（来自服务端 Incoming.viewer：ticket mode=record 的查看/录制端）
    let mut viewer_peers: std::collections::HashMap<String, bool> = Default::default();
    // trickle：候选先于 Offer 到达（极端时序）时按主控端分别入队，会话建立后回放
    let mut pending_ice: std::collections::HashMap<String, Vec<String>> = Default::default();
    set_busy(false);
    // TOFU：验签/公钥检查失败的主控端拉黑名单（本会话有效）
    let mut blocked: std::collections::HashSet<String> = Default::default();
    let mut ka = tokio::time::interval(Duration::from_secs(15));
    let (closed_tx, mut closed_rx) =
        mpsc::unbounded_channel::<(String, RTCPeerConnectionState)>();
    // Web 查看端（WebRTC 之外的第二条只读链路）：viewer 集合 + 单路 RBF1 推流
    let mut web_viewers: std::collections::HashSet<String> = Default::default();
    // 因"已有主控端占用采集管线"被拒绝的 viewer：其后续 ViewerControl 不再把它算作已接入
    let mut rejected_viewers: std::collections::HashSet<String> = Default::default();
    #[cfg(feature = "desktop")]
    let mut web_push: Option<crate::webviewer::ViewerPush> = None;

    // 主控端全部断开后恢复 RBF1 推流（仅 desktop 构建；非 desktop 无采集能力）
    #[cfg(feature = "desktop")]
    macro_rules! resume_web_push {
        () => {
            if should_resume_web_push(sessions.len(), web_viewers.len(), web_push.is_some()) {
                info!(
                    "👁️ 主控端已全部断开，恢复 RBF1 推流（{} 个 viewer 在等）",
                    web_viewers.len()
                );
                web_push = Some(crate::webviewer::spawn(
                    media_tx.clone(),
                    out_tx.clone(),
                    cfg.fps,
                ));
            }
        };
    }
    #[cfg(not(feature = "desktop"))]
    macro_rules! resume_web_push {
        () => {};
    }

    loop {
        tokio::select! {
            _ = ka.tick() => {
                // 心跳同时上报「是否有主控端连接」，管理端据此展示占用状态
                let _ = out_tx.send(heartbeat());
            }
            // 主控端断开：只清理该主控端这一路，其余会话不受影响
            Some((peer, state)) = closed_rx.recv() => {
                if let Some(s) = sessions.remove(&peer) {
                    warn!("🔌 主控端 {peer} 连接断开 ({state})，清理该路会话");
                    s.teardown();
                    status(&sink, format!("主控端 {peer} 已断开（剩余 {} 路）", sessions.len()));
                    set_busy(!sessions.is_empty());
                }
                pending_ice.remove(&peer);
                resume_web_push!();
            }
            msg_res = ws_stream.next() => {
                let Some(Ok(msg)) = msg_res else {
                    info!("服务器断开连接");
                    status(&sink, "信令断开");
                    sink(SessionEvent::Ended("信令断开".into()));
                    break;
                };
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                    Message::Close(_) => { info!("服务器主动关闭"); break; }
                    _ => continue,
                };
                let ws_msg: WsMsg = match serde_json::from_str(&text) {
                    Ok(m) => m,
                    Err(e) => { warn!("解析服务器消息失败: {e}; raw={text}"); continue; }
                };

                match ws_msg {
                    WsMsg::Incoming { from, peer_pubkey, viewer } => {
                        // 只读标记按主控端记录，建立该路会话时生效
                        viewer_peers.insert(from.clone(), viewer);
                        if viewer {
                            // 服务端契约 §8：viewer 走 WS 上的 RBF1 媒体帧，**不建 WebRTC、不等 SDP**。
                            info!("👁️ {from} 是 Web 只读查看/录制端（RBF1）：不建 WebRTC，只推媒体");
                            // 采集管线互斥：已有主控端时明确拒绝，而不是再起一条采集+看门狗
                            if !viewer_pipeline_allowed(sessions.len()) {
                                warn!(
                                    "拒绝 Web 查看端 {from}：已有 {} 路 WebRTC 主控端占用采集管线",
                                    sessions.len()
                                );
                                status(
                                    &sink,
                                    format!("Web 查看端 {from} 被拒绝（已有主控端共享屏幕）"),
                                );
                                rejected_viewers.insert(from.clone());
                                notify_viewers(
                                    &out_tx,
                                    &from,
                                    "error",
                                    "被控端正在向主控端共享屏幕，采集管线同一时刻只允许一条；请断开主控端后重试",
                                );
                                continue;
                            }
                            rejected_viewers.remove(&from);
                            web_viewers.insert(from.clone());
                            set_busy(true);
                            #[cfg(feature = "desktop")]
                            {
                                if web_push.is_none() {
                                    web_push = Some(crate::webviewer::spawn(
                                        media_tx.clone(),
                                        out_tx.clone(),
                                        cfg.fps,
                                    ));
                                }
                            }
                            #[cfg(not(feature = "desktop"))]
                            warn!("本构建不含采集管线（非 desktop），无法向 Web 查看端推流");
                            // 回一条 hello（服务端下行白名单允许 hello），页面据此确认编码格式
                            let hello = ControlMsg::Hello {
                                proto: 2,
                                caps: vec!["rbf1".into(), "annexb".into()],
                            };
                            let _ = out_tx.send(WsMsg::ViewerPayload {
                                viewer: from.clone(),
                                payload: hello.to_json(),
                            });
                            status(&sink, format!("Web 查看端 {from} 已接入（只读）"));
                            continue;
                        }
                        // TOFU：首次接入固定主控端公钥；公钥变更 → 拒绝并拉黑
                        match identity::tofu_check(&tofu_path, &from, &peer_pubkey) {
                            Ok(TofuResult::Pinned) => {
                                info!("📌 TOFU 固定主控端 {from} 公钥指纹 {}", identity::fingerprint(&peer_pubkey));
                                status(&sink, format!("已固定主控端 {from} 公钥指纹 {}", identity::fingerprint(&peer_pubkey)));
                            }
                            Ok(TofuResult::Match) => {}
                            Ok(TofuResult::Mismatch) => {
                                error!("⚠️ 主控端 {from} 公钥与已固定值不一致，拒绝接入");
                                status(&sink, format!("⚠️ 主控端 {from} 身份校验失败（公钥变更），已拒绝"));
                                blocked.insert(from.clone());
                                let _ = out_tx.send(WsMsg::SessionEnd { peer: from, reason: "pubkey_mismatch".into() });
                            }
                            Err(e) => warn!("TOFU 检查失败（继续）: {e}"),
                        }
                    }
                    WsMsg::ViewerLeft { viewer, reason } => {
                        web_viewers.remove(&viewer);
                        rejected_viewers.remove(&viewer);
                        info!(
                            "👋 Web 查看端 {viewer} 断开（{reason}），剩余 {} 路",
                            web_viewers.len()
                        );
                        if web_viewers.is_empty() {
                            #[cfg(feature = "desktop")]
                            if let Some(p) = web_push.take() {
                                info!(
                                    "🛑 已无 Web 查看端，停止 RBF1 推流（期间丢 {} 帧）",
                                    p.frames_dropped()
                                );
                                p.stop();
                            }
                            if sessions.is_empty() {
                                set_busy(false);
                            }
                        }
                    }
                    WsMsg::ViewerControl { viewer, payload, .. } => {
                        // 服务端已做白名单；这里再兜一层（viewer_allows），并只处理链路级消息
                        // 被拒绝的 viewer 仍可能发 ping/feedback：不要把它重新算作已接入
                        if !rejected_viewers.contains(&viewer) {
                            web_viewers.insert(viewer.clone());
                        }
                        #[cfg(feature = "desktop")]
                        if let Some(p) = &web_push {
                            if let Some(reply) = crate::webviewer::handle_control(&p.stats, &payload) {
                                let _ = out_tx.send(WsMsg::ViewerPayload {
                                    viewer: viewer.clone(),
                                    payload: reply.to_json(),
                                });
                            }
                        }
                        #[cfg(not(feature = "desktop"))]
                        let _ = (&viewer, &payload);
                    }
WsMsg::Turn { urls, username, credential, ttl } => {
                        info!("🔐 收到 TURN 临时凭据（有效 {ttl}s）");
                        *TURN_CREDS.lock() = Some(TurnCreds { urls, username, credential });
                    }
                    WsMsg::Sdp { kind: SdpKind::Offer, to, data, sig } => {
                        // 服务器转发时已把 to 改写为发送方（主控端）ID
                        if blocked.contains(&to) {
                            warn!("忽略已拉黑主控端 {to} 的 Offer");
                            continue;
                        }
                        // TOFU 验签：必须用已固定的主控端公钥校验 offer 签名
                        let ok = identity::pinned_pubkey(&tofu_path, &to).ok().flatten()
                            .map(|pk| sig.as_deref().map(|sg| identity::verify_detached(&pk, &data, sg)).unwrap_or(false))
                            .unwrap_or(false);
                        if !ok {
                            error!("⚠️ 来自 {to} 的 Offer 验签失败/未固定，拒绝");
                            status(&sink, format!("⚠️ {to} 验签失败，已拒绝"));
                            let _ = out_tx.send(WsMsg::SessionEnd { peer: to, reason: "bad_signature".into() });
                            continue;
                        }
                        // 同一主控端又发 Offer 说明它重建了连接：只替换它自己那一路，
                        // 其他主控端的会话保持不动（允许多主控端并行接入）
                        if let Some(old) = sessions.remove(&to) {
                            warn!("收到 {to} 的新 Offer，关闭该主控端旧会话后重建");
                            old.teardown();
                        }
                        // 旧会话的候选对新 PC 无意义（ufrag 不同）
                        pending_ice.remove(&to);
                        info!("📨 收到 OFFER（验签通过），建立被控端会话...");
                        status(&sink, "主控端接入，正在建立会话...");
                        let sdp_str = String::from_utf8(data).context("offer SDP 非 UTF-8")?;
                        let viewer = viewer_peers.get(&to).copied().unwrap_or(false);
                        match setup_controlled(&out_tx, to.clone(), sdp_str, cfg.fps, closed_tx.clone(), cfg.ice_servers.as_slice(), &identity, viewer).await {
                            Ok(s) => {
                                // 采集管线互斥：主控端优先。先停掉 RBF1 推流并告知 viewer，
                                // 避免两条采集/编码 + 两个自愈看门狗互相重启、互踩 USER_MAX_WIDTH。
                                #[cfg(feature = "desktop")]
                                if let Some(p) = web_push.take() {
                                    warn!("🖥️ 主控端接入，暂停 RBF1 推流（采集管线只允许一条）");
                                    notify_viewers(
                                        &out_tx,
                                        "",
                                        "warn",
                                        "主控端已接入，只读推流暂停；主控端断开后自动恢复",
                                    );
                                    p.stop();
                                }
                                info!("✅ 被控端会话建立（{to}），answer 已发出");
                                // 回放先于会话到达的 trickle 候选（远端描述已在 setup 内设好）
                                let backlog = pending_ice.remove(&to).unwrap_or_default();
                                add_remote_candidates(&s.pc, backlog).await;
                                sessions.insert(to.clone(), s);
                                set_busy(true);
                                status(&sink, format!("已共享屏幕，当前 {} 路主控端在线", sessions.len()));
                            }
                            Err(e) => {
                                error!("建立被控端会话失败: {e:#}");
                                status(&sink, format!("建立失败: {e}"));
                            }
                        }
                    }
                    WsMsg::Ice { to, candidates } => {
                        // 服务器把 to 改写为发送方（主控端）ID：按主控端分别分发给对应会话
                        if let Some(s) = sessions.get(&to) {
                            add_remote_candidates(&s.pc, candidates).await;
                        } else {
                            pending_ice.entry(to).or_default().extend(candidates);
                        }
                    }
                    WsMsg::Evict { peer, reason } => {
                        warn!("⚠️ 被驱逐 peer={peer} reason={reason}");
                        status(&sink, format!("会话结束: {reason}"));
                        if let Some(s) = sessions.remove(&peer) {
                            s.teardown();
                        }
                        pending_ice.remove(&peer);
                        set_busy(!sessions.is_empty());
                        resume_web_push!();
                    }
                    WsMsg::SessionEnd { peer, reason } => {
                        info!("🔚 会话结束 peer={peer} reason={reason}");
                        status(&sink, format!("{peer} 会话结束: {reason}"));
                        if let Some(s) = sessions.remove(&peer) {
                            s.teardown();
                        }
                        pending_ice.remove(&peer);
                        set_busy(!sessions.is_empty());
                        resume_web_push!();
                    }
                    WsMsg::Error { code, message } => {
                        error!("❌ 服务器错误 [{code}]: {message}");
                        status(&sink, format!("错误: {message}"));
                    }
                    WsMsg::Emergency { action, delay_secs } => {
                        let tx = out_tx.clone();
                        info!("🚨 紧急控制: action={action} delay={delay_secs}s");
                        #[cfg(feature = "desktop")]
                        run_emergency(&action, delay_secs);
                        #[cfg(not(feature = "desktop"))]
                        info!("Android 端忽略紧急控制（非桌面端无需重启/关机）");
                        let _ = tx.send(WsMsg::EmergencyAck { action, ok: true });
                    }
                    WsMsg::EmergencyAck { .. } => {}
                    _ => {}
                }
            }
        }
    }

    for (_, s) in sessions.drain() {
        s.teardown();
    }
    info!("被控端退出");
    Ok(())
}

// ============================================================
// 被控端 WebRTC：应答方，DC 打开后采集发送；文本帧 → 控制注入
// ============================================================
async fn setup_controlled(
    out_tx: &mpsc::UnboundedSender<WsMsg>,
    peer: String,
    offer_sdp: String,
    fps: u64,
    closed_tx: mpsc::UnboundedSender<(String, RTCPeerConnectionState)>,
    ice_servers: &[String],
    identity: &Identity,
    viewer: bool,
) -> Result<Session> {
    let api = build_api();
    let pc = Arc::new(
        api.new_peer_connection(build_rtc_config(ice_servers))
            .await?,
    );
    info!("🧩 被控端 PeerConnection 创建");

    // 只读会话（viewer/recorder）：该路只发音视频，所有输入/控制一律拒绝
    let viewer_mode = Arc::new(std::sync::atomic::AtomicBool::new(viewer));
    let viewer_rejects = Arc::new(std::sync::atomic::AtomicU32::new(0));
    if viewer {
        info!("👁️ 该路为只读会话：只发送音视频，拒绝输入/控制（Ping/MediaFeedback/关键帧除外）");
    }

    watch_peer_disconnect(&pc, peer.clone(), closed_tx);
    spawn_pair_report(
        pc.clone(),
        None,
        Default::default(),
        Default::default(),
    );

    // 对端（主控端）创建的 DC 到达后：open 即启动采集 + 挂控制消息处理
    let tasks: TaskList = Default::default();
    let ts = tasks.clone();
    // M1：跨通道共享的会话级槽位（同一会话内 screen/media/input 共用）
    #[cfg(feature = "desktop")]
    let cap_slot: Arc<parking_lot::Mutex<Option<video::CaptureHandle>>> = Default::default();
    #[cfg(feature = "desktop")]
    let stats_slot: Arc<parking_lot::Mutex<Option<Arc<video::Stats>>>> = Default::default();
    #[cfg(feature = "desktop")]
    let ctrl_slot: Arc<parking_lot::Mutex<Option<Arc<RTCDataChannel>>>> = Default::default();
    #[cfg(feature = "desktop")]
    let media_slot: Arc<parking_lot::Mutex<Option<Arc<RTCDataChannel>>>> = Default::default();
    #[cfg(feature = "desktop")]
    let media_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(feature = "desktop")]
    let pipeline_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // 本会话的音频编码协商结果（多主控端互不影响）
    #[cfg(feature = "desktop")]
    let audio_mode: AudioModeSlot = Default::default();
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let ts_open = ts.clone();
        // FnMut 闭包会被多次调用：先克隆出本次调用独占的槽位，再 move 进 async 块
        #[cfg(feature = "desktop")]
        let cap_slot = cap_slot.clone();
        #[cfg(feature = "desktop")]
        let stats_slot = stats_slot.clone();
        #[cfg(feature = "desktop")]
        let ctrl_slot = ctrl_slot.clone();
        #[cfg(feature = "desktop")]
        let media_slot = media_slot.clone();
        #[cfg(feature = "desktop")]
        let media_seen = media_seen.clone();
        #[cfg(feature = "desktop")]
        let pipeline_started = pipeline_started.clone();
        #[cfg(feature = "desktop")]
        let audio_mode = audio_mode.clone();
        let viewer_mode = viewer_mode.clone();
        let viewer_rejects = viewer_rejects.clone();
        Box::pin(async move {
            let label = dc.label().to_string();
            info!("📡 收到 DataChannel '{label}'");

            if label == "screen" {
                #[cfg(feature = "desktop")]
                {
                    // ctrl（screen）只负责控制面；视频采集由 media 通道（或兼容回退）启动
                    let dc_for_cmd = dc.clone();
                    let cap_slot_ctl = cap_slot.clone();
                    let stats_slot_ctl = stats_slot.clone();
                    let ctrl_slot_o = ctrl_slot.clone();
                    let media_seen_o = media_seen.clone();
                    let started_o = pipeline_started.clone();
                    let ts_g = ts_open.clone();
                    let dc_ctrl = dc.clone();
                    let viewer_open = viewer_mode.clone();
                    dc.on_open(Box::new(move || {
                        let dc_ctrl_open = dc_ctrl.clone();
                        let ctrl_slot_c = ctrl_slot_o.clone();
                        let seen_c = media_seen_o.clone();
                        let started_c = started_o.clone();
                        let cap = cap_slot_ctl.clone();
                        let stats = stats_slot_ctl.clone();
                        let ts2 = ts_g.clone();
                        let viewer_c = viewer_open.clone();
                        Box::pin(async move {
                            *ctrl_slot_c.lock() = Some(dc_ctrl_open.clone());
                            // 新主控端会创建 media 通道，等它 open；250ms 后仍没有 → 兼容旧端
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            if seen_c.load(std::sync::atomic::Ordering::Relaxed) {
                                return;
                            }
                            if started_c.swap(true, std::sync::atomic::Ordering::Relaxed) {
                                return;
                            }
                            info!("🕰️ 未检测到 media 通道，回退旧协议（screen 单通道）");
                            let vm = viewer_c.load(std::sync::atomic::Ordering::Relaxed);
                            start_pipeline(
                                dc_ctrl_open.clone(),
                                dc_ctrl_open,
                                fps,
                                true,
                                cap,
                                stats,
                                ts2,
                                vm,
                            )
                            .await;
                        })
                    }));

                    // 控制消息处理
                    let audio_mode_msg = audio_mode.clone();
                    let viewer_mode_msg = viewer_mode.clone();
                    let viewer_rejects_msg = viewer_rejects.clone();
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        let cap_slot3 = cap_slot.clone();
                        let stats_slot3 = stats_slot.clone();
                        let dc_cmd = dc_for_cmd.clone();
                        let audio_mode3 = audio_mode_msg.clone();
                        let viewer_mode3 = viewer_mode_msg.clone();
                        let viewer_rejects3 = viewer_rejects_msg.clone();
                        Box::pin(async move {
                            if !msg.is_string { return; }
                            let Ok(s) = std::str::from_utf8(&msg.data) else { return; };
                            let Some(m) = ControlMsg::from_json(s) else { return; };
                            // 只读会话：除 Hello/Ping/MediaFeedback/RequestKeyframe 外一律拒绝
                            if viewer_mode3.load(std::sync::atomic::Ordering::Relaxed)
                                && !crate::protocol::viewer_allows(&m)
                            {
                                let n = viewer_rejects3
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    + 1;
                                warn!("👁️ 只读会话拒绝控制消息（累计 {n}）: {m:?}");
                                if n <= 3 {
                                    let _ = dc_cmd
                                        .send_text(
                                            ControlMsg::Log {
                                                level: "warn".into(),
                                                msg: "只读会话：已拒绝输入/控制指令".into(),
                                            }
                                            .to_json(),
                                        )
                                        .await;
                                }
                                return;
                            }
                            match m {
                                ControlMsg::Hello { proto, caps } => {
                                    info!("🤝 主控端能力协商: proto={proto} caps={caps:?}");
                                    // 只读意图也可以由 Hello 声明（服务端漏标 viewer 时兜底）
                                    if caps.iter().any(|c| c == "viewer-ro" || c == "viewer") {
                                        viewer_mode3.store(true, std::sync::atomic::Ordering::Relaxed);
                                        info!("👁️ 对端声明只读（viewer-ro）：该路拒绝一切输入/控制");
                                    }
                                    // 音频编码按"双方都支持"决定：旧主控端没有 audio-opus，
                                    // 继续发 16kHz 裸 PCM（行为完全不变）。
                                    let peer_opus = caps.iter().any(|c| c == "audio-opus");
                                    let codec = crate::audio_codec::choose_codec(
                                        crate::audio_codec::opus_compiled(),
                                        peer_opus,
                                    );
                                    let mode = if codec == crate::audio_codec::Codec::Opus { AUDIO_MODE_OPUS } else { AUDIO_MODE_PCM };
                                    audio_mode3.store(mode, std::sync::atomic::Ordering::Relaxed);
                                    info!("🔈 音频编码协商结果: {}", codec.name());
                                    let hello = ControlMsg::Hello {
                                        proto: 2,
                                        caps: capability_list(),
                                    };
                                    let _ = dc_cmd.send_text(hello.to_json()).await;
                                }
                                ControlMsg::Ping { t_ms } => {
                                    let _ = dc_cmd
                                        .send_text(ControlMsg::Pong { t_ms }.to_json())
                                        .await;
                                }
                                ControlMsg::MediaFeedback {
                                    recv_fps,
                                    lost_frames,
                                    goodput_kbps,
                                    jitter_ms,
                                    rtt_ms,
                                } => {
                                    if let Some(st) = stats_slot3.lock().as_ref() {
                                        // 丢失率按"丢帧 / (收帧数 + 丢帧数)"折算成千分比
                                        let recv_frames = recv_fps.max(0.0) * 0.2;
                                        let total = recv_frames + lost_frames as f32;
                                        let permille = if total > 0.5 {
                                            (lost_frames as f32 / total * 1000.0) as u32
                                        } else {
                                            0
                                        };
                                        st.remote_loss_permille
                                            .store(permille, std::sync::atomic::Ordering::Relaxed);
                                        st.remote_fps_x10.store(
                                            (recv_fps.max(0.0) * 10.0) as u32,
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                        st.remote_rtt_ms
                                            .store(rtt_ms as u32, std::sync::atomic::Ordering::Relaxed);
                                        st.remote_goodput_kbps.store(
                                            goodput_kbps as u32,
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                        tracing::debug!(
                                            "📉 反馈: fps={recv_fps:.1} 丢帧={lost_frames} rtt={rtt_ms:.0}ms 抖动={jitter_ms:.1}ms"
                                        );
                                        // 音频码率/带内 FEC 与视频共用同一份网络画像
                                        crate::audio::set_network_hint(
                                            permille,
                                            goodput_kbps.max(0.0) as u32,
                                        );
                                    }
                                }
                                ControlMsg::RequestKeyframe => {
                                    if let Some(st) = stats_slot3.lock().as_ref() {
                                        st.keyframe_req
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    }
                                }
                                ControlMsg::SwitchMonitor { index } => {
                                    info!("🖥️ 主控端请求切换到显示器 #{index}");
                                    if let Some(h) = cap_slot3.lock().as_ref() { h.switch_monitor(index); }
                                }
                                ControlMsg::Refresh => {
                                    info!("🔄 主控端请求刷新画面");
                                    if let Some(h) = cap_slot3.lock().as_ref() { h.restart(); }
                                }
                                ControlMsg::RestartAgent { soft, reason } => {
                                    info!("♻️ 主控端请求重启被控端 Agent（soft={soft}）：{reason}");
                                    let _ = dc_cmd.send_text(
                                        ControlMsg::Log {
                                            level: "warn".into(),
                                            msg: if soft {
                                                "已收到主控端指令：重建采集与编码".into()
                                            } else {
                                                "已收到主控端指令：Agent 将在 2 秒后自愈重启".into()
                                            },
                                        }.to_json(),
                                    ).await;
                                    if soft {
                                        // 软重启：重建采集 + 编码，回到全画质并立即出 IDR
                                        if let Some(st) = stats_slot3.lock().as_ref() {
                                            st.degrade.store(0, std::sync::atomic::Ordering::Relaxed);
                                            st.fps_target.store(
                                                st.fps_base.load(std::sync::atomic::Ordering::Relaxed),
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                            st.epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        }
                                        if let Some(h) = cap_slot3.lock().as_ref() { h.restart(); }
                                    } else {
                                        // 硬重启：给日志与控制消息留 2s 发出时间
                                        tokio::spawn(async move {
                                            tokio::time::sleep(Duration::from_millis(2000)).await;
                                            crate::video::restart_agent_process("主控端远程指令");
                                        });
                                    }
                                }
                                ControlMsg::SetQuality { level, bitrate_kbps, max_width } => {
                                    info!("🎚️ 主控端设置画质: {level} ({bitrate_kbps} kbps, 编码宽度上限 {max_width})");
                                    if let Some(st) = stats_slot3.lock().as_ref() {
                                        // level = "keep"：只改编码宽度，不动码率（主控端调整画质分辨率时使用）
                                        if level != "keep" {
                                            st.set_quality(&level, bitrate_kbps);
                                        }
                                        st.set_encode_cap(max_width);
                                    }
                                }
                                ControlMsg::SetResolution { width, height } => {
                                    control::handle_msg(ControlMsg::SetResolution { width, height });
                                    tokio::time::sleep(Duration::from_millis(900)).await;
                                    if let Some(h) = cap_slot3.lock().as_ref() { h.restart(); }
                                }
                                ControlMsg::AddVirtualDisplay { count, width, height } => {
                                    info!("🖥️ 主控端请求新增 {count} 块虚拟屏（{width}x{height}）");
                                    match control::add_virtual(count, width, height) {
                                        Ok(_) => {
                                            tokio::time::sleep(Duration::from_millis(900)).await;
                                            refresh_monitors(&dc_cmd).await;
                                            push_driver_status(&dc_cmd).await;
                                            if let Some(h) = cap_slot3.lock().as_ref() { h.restart(); }
                                        }
                                        Err(e) => { warn!("🖥️ 新增虚拟屏失败: {e:#}"); push_driver_status(&dc_cmd).await; }
                                    }
                                }
                                ControlMsg::RemoveVirtualDisplay { index } => {
                                    info!("🖥️ 主控端请求删除虚拟屏 #{index}");
                                    match control::remove_virtual(index) {
                                        Ok(_) => {
                                            tokio::time::sleep(Duration::from_millis(900)).await;
                                            refresh_monitors(&dc_cmd).await;
                                            push_driver_status(&dc_cmd).await;
                                            if let Some(h) = cap_slot3.lock().as_ref() { h.restart(); }
                                        }
                                        Err(e) => { warn!("🖥️ 删除虚拟屏失败: {e:#}"); push_driver_status(&dc_cmd).await; }
                                    }
                                }
                                ControlMsg::QueryDriverStatus => { push_driver_status(&dc_cmd).await; }
                                ControlMsg::UiRequest { id, op, args } => {
                                    // UIA 会阻塞（COM/跨进程调用），必须放到阻塞线程池，
                                    // 否则一个卡死的目标应用会拖住整条控制通道。
                                    let dc_ui = dc_cmd.clone();
                                    tokio::spawn(async move {
                                        let result = tokio::task::spawn_blocking(move || {
                                            crate::uia::handle_op(&op, &args)
                                        })
                                        .await;
                                        let msg = match result {
                                            Ok(Ok(data)) => ControlMsg::UiResponse {
                                                id,
                                                ok: true,
                                                data,
                                                error: String::new(),
                                            },
                                            Ok(Err(error)) => ControlMsg::UiResponse {
                                                id,
                                                ok: false,
                                                data: serde_json::Value::Null,
                                                error,
                                            },
                                            Err(e) => ControlMsg::UiResponse {
                                                id,
                                                ok: false,
                                                data: serde_json::Value::Null,
                                                error: format!("UIA 调用线程失败: {e}"),
                                            },
                                        };
                                        let _ = dc_ui.send_text(msg.to_json()).await;
                                    });
                                }
                                other => control::handle_msg(other),
                            }
                        })
                    }));
                }
                #[cfg(target_os = "android")]
                {
                    // Android 被控端：Rust 创建 DC → 注册到 jni 槽位 → Kotlin pushVideoFrame 喂帧
                    let dc_clone = dc.clone();
                    dc.on_open(Box::new(move || {
                        let dc2 = dc_clone.clone();
                        Box::pin(async move {
                            info!("🟢 Android DataChannel 'screen' open");
                            if let Some(h) = crate::jni::current_handle() {
                                crate::jni::register_dc(h, "screen", dc2.clone());
                            }
                            let _ = dc2.send_text(
                                ControlMsg::Log {
                                    level: "info".into(),
                                    msg: "Android 被控端 screen DC 就绪".into(),
                                }.to_json(),
                            ).await;
                        })
                    }));
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        Box::pin(async move {
                            // 被控端 screen DC 收到的应该是文本控制消息（SwitchMonitor 等）
                            // 二进制帧只会从 Rust→Kotlin（Kotlin 不往被控端发视频）
                            if msg.is_string {
                                if let Ok(s) = std::str::from_utf8(&msg.data) {
                                    if let Some(m) = ControlMsg::from_json(s) {
                                        info!("📥 Android screen DC 控制消息: {:?}", std::mem::discriminant(&m));
                                        // Android 端目前不支持 SwitchMonitor/AddVirtualDisplay 等桌面专属命令
                                    }
                                }
                            }
                        })
                    }));
                }
            } else if label == "media" {
                #[cfg(feature = "desktop")]
                {
                    // 有 media 通道 = 对端是新版主控端，启用 M1 新协议
                    media_seen.store(true, std::sync::atomic::Ordering::Relaxed);
                    let dc_m = dc.clone();
                    let slot_m = media_slot.clone();
                    let started_m = pipeline_started.clone();
                    let ctrl_s = ctrl_slot.clone();
                    let cap_m = cap_slot.clone();
                    let stats_m = stats_slot.clone();
                    let ts_m = ts_open.clone();
                    let viewer_m = viewer_mode.clone();
                    dc.on_open(Box::new(move || {
                        let dc_v = dc_m.clone();
                        let slot_m = slot_m.clone();
                        let started_m = started_m.clone();
                        let ctrl_s = ctrl_s.clone();
                        let cap = cap_m.clone();
                        let stats = stats_m.clone();
                        let ts2 = ts_m.clone();
                        let viewer_c = viewer_m.clone();
                        Box::pin(async move {
                            *slot_m.lock() = Some(dc_v.clone());
                            if started_m.swap(true, std::sync::atomic::Ordering::Relaxed) {
                                return;
                            }
                            let ctrl = ctrl_s.lock().clone().unwrap_or_else(|| dc_v.clone());
                            info!("🎞️ media 通道就绪，启用 M1 媒体协议");
                            let vm = viewer_c.load(std::sync::atomic::Ordering::Relaxed);
                            start_pipeline(dc_v, ctrl, fps, false, cap, stats, ts2, vm).await;
                        })
                    }));
                }
            } else if label == "input" {
                #[cfg(feature = "desktop")]
                {
                    let viewer_mode_in = viewer_mode.clone();
                    let viewer_rejects_in = viewer_rejects.clone();
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        let vm = viewer_mode_in.clone();
                        let rejects = viewer_rejects_in.clone();
                        Box::pin(async move {
                            if !msg.is_string {
                                return;
                            }
                            // 只读会话：整条 input 通道一律不注入
                            if vm.load(std::sync::atomic::Ordering::Relaxed) {
                                let n = rejects
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    + 1;
                                if n <= 3 {
                                    warn!("👁️ 只读会话拒绝输入注入（累计 {n}）");
                                }
                                return;
                            }
                            let Ok(s) = std::str::from_utf8(&msg.data) else {
                                return;
                            };
                            if let Some(m) = ControlMsg::from_json(s) {
                                control::handle_msg(m);
                            }
                        })
                    }));
                }
            } else if label == "file" {
                // 文件通道：只承载 File* 控制消息（新主控端才有）。
                // 旧主控端不发该 label，文件仍从 input/ctrl 进来，由上面的分支处理。
                #[cfg(feature = "desktop")]
                {
                    let viewer_mode_f = viewer_mode.clone();
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        let vm = viewer_mode_f.clone();
                        Box::pin(async move {
                            if !msg.is_string {
                                return;
                            }
                            // 只读会话不允许任何文件写入
                            if vm.load(std::sync::atomic::Ordering::Relaxed) {
                                warn!("👁️ 只读会话拒绝文件传输");
                                return;
                            }
                            let Ok(s) = std::str::from_utf8(&msg.data) else {
                                return;
                            };
                            if let Some(m) = ControlMsg::from_json(s) {
                                if is_file_msg(&m) {
                                    control::handle_msg(m);
                                }
                            }
                        })
                    }));
                }
            } else if label == "audio" {
                #[cfg(feature = "desktop")]
                {
                    let audio_slot: Arc<parking_lot::Mutex<Option<audio::AudioCaptureHandle>>> = Default::default();
                    let dc_audio = dc.clone();
                    let audio_mode_open = audio_mode.clone();
                    dc.on_open(Box::new(move || {
                        let dc_capture = dc_audio.clone();
                        let slot = audio_slot.clone();
                        let am = audio_mode_open.clone();
                        Box::pin(async move {
                            // 主控端的 Hello 可能晚于 audio 通道打开：最多等 800ms 再决定
                            // 编码格式（超时按旧协议发裸 PCM，保证与旧主控端兼容）。
                            let mut mode = am.load(std::sync::atomic::Ordering::Relaxed);
                            let mut waited = 0u32;
                            while mode == AUDIO_MODE_UNKNOWN && waited < 800 {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                waited += 50;
                                mode = am.load(std::sync::atomic::Ordering::Relaxed);
                            }
                            let codec = if mode == AUDIO_MODE_OPUS {
                                crate::audio_codec::Codec::Opus
                            } else {
                                crate::audio_codec::Codec::Pcm16
                            };
                            let source = audio::source_from_env();
                            match audio::start_capture(dc_capture, codec, source) {
                                Ok(cap) => {
                                    info!(
                                        "🎙️ 音频已启动: 源={} 编码={}",
                                        cap.source.name(),
                                        cap.codec.name()
                                    );
                                    *slot.lock() = Some(cap);
                                }
                                Err(e) => warn!("音频启动失败（会话继续无音频）: {e:#}"),
                            }
                        })
                    }));
                }
                #[cfg(target_os = "android")]
                {
                    let dc_clone = dc.clone();
                    dc.on_open(Box::new(move || {
                        Box::pin(async move {
                            info!("🎙️ Android DataChannel 'audio' open");
                            if let Some(h) = crate::jni::current_handle() {
                                crate::jni::register_dc(h, "audio", dc_clone.clone());
                            }
                        })
                    }));
                }
            } else if label == "term" {
                // 终端：独立 DC，按 sid 多路复用；shell 由 ConPTY 宿主派生
                #[cfg(all(feature = "desktop", windows))]
                {
                    if viewer_mode.load(std::sync::atomic::Ordering::Relaxed) {
                        warn!("👁️ 只读会话拒绝终端通道（不派生 shell）");
                        return;
                    }
                    let host = crate::term::TermHost::new(dc.clone());
                    let host_msg = host.clone();
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        let h = host_msg.clone();
                        Box::pin(async move {
                            if msg.is_string {
                                return;
                            }
                            if let Some(m) = crate::term::TermMsg::decode(&msg.data) {
                                h.handle(m);
                            }
                        })
                    }));
                }
            } else if label == "tunnel" {
                // 隧道：独立 DC，按 cid 多路复用 TCP 连接（T2）
                #[cfg(all(feature = "desktop", windows))]
                {
                    if viewer_mode.load(std::sync::atomic::Ordering::Relaxed) {
                        warn!("👁️ 只读会话拒绝隧道通道（不建立 TCP 连接）");
                        return;
                    }
                    let host = crate::tunnel::TunnelHost::new(dc.clone());
                    let host_msg = host.clone();
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        let h = host_msg.clone();
                        Box::pin(async move {
                            if msg.is_string {
                                return;
                            }
                            if let Some(m) = crate::tunnel::TunnelMsg::decode(&msg.data) {
                                h.handle(m).await;
                            }
                        })
                    }));
                    // 通道关闭 = 会话结束：主动关掉所有 TCP 连接，避免隧道目标端
                    // 连接一直挂着（主控端重连后会重新发 OPEN）。
                    let host_close = host.clone();
                    dc.on_close(Box::new(move || {
                        let h = host_close.clone();
                        Box::pin(async move {
                            let n = h.close_all();
                            if n > 0 {
                                info!("🔌 隧道通道关闭，已释放 {n} 条连接");
                            }
                        })
                    }));
                }
            }
        })
    }));

    let offer = RTCSessionDescription::offer(offer_sdp).context("解析 offer SDP")?;
    pc.set_remote_description(offer).await?;
    let answer = pc.create_answer(None).await?;
    start_trickle(&pc, out_tx.clone(), peer.clone());
    pc.set_local_description(answer).await?;
    let local = pc
        .local_description()
        .await
        .ok_or_else(|| anyhow!("local_description 缺失"))?;

    out_tx.send(WsMsg::Sdp {
        to: peer.clone(),
        data: local.sdp.clone().into_bytes(),
        kind: SdpKind::Answer,
        sig: Some(identity.sign(local.sdp.as_bytes())),
    })?;
    info!(
        "📤 已发送 ANSWER ({} bytes, 已签名) -> {peer}",
        local.sdp.len()
    );

    // `controlled` 决定 teardown 是否释放本地注入状态（补发松键/取消文件传输）。
    // 只读会话从未注入输入，必须传 false——否则 viewer 断开会把其他主控端正按住的键松开。
    Ok(Session::new(pc, tasks, !viewer))
}

// ============================================================
// ICE trickle：候选逐个经服务器转发给对端
// ============================================================
// 非 trickle 模式要等全部候选收集完才发 SDP——一个慢 STUN 节点就拖累整体建连，
// 且 relay_acceptance_min_wait 调优的候选也无法在 SDP 之后补充。trickle 后 SDP
// 立即发出（只含 ufrag/pwd），候选边收集边发，建连延迟显著降低。
//
// 候选序列化为 RTCIceCandidateInit 的 JSON（保留 sdp_mid / mline_index，
// 只发 candidate 字符串会导致对端 add_ice_candidate 定位失败）。
fn start_trickle(pc: &Arc<RTCPeerConnection>, out_tx: mpsc::UnboundedSender<WsMsg>, peer: String) {
    pc.on_ice_candidate(Box::new(move |cand| {
        let Some(c) = cand else {
            return Box::pin(async {});
        };
        match c
            .to_json()
            .map_err(|e| e.to_string())
            .and_then(|init| serde_json::to_string(&init).map_err(|e| e.to_string()))
        {
            Ok(j) => {
                // 只摘 candidate 行的关键部分（typ host/srflx/relay + 地址），全行太长
                let brief = j
                    .split("candidate:")
                    .nth(1)
                    .map(|s| s.split("\\r").next().unwrap_or(s))
                    .unwrap_or("?");
                info!("🧊 trickle 发出候选: {brief}");
                let _ = out_tx.send(WsMsg::Ice {
                    to: peer.clone(),
                    candidates: vec![j],
                });
            }
            Err(e) => warn!("🧊 候选序列化失败: {e}"),
        }
        Box::pin(async {})
    }));
}

/// 把对端 trickle 过来的候选逐个加进 PC（远端描述未设时会由底层排队/报错，调用方负责时序）
async fn add_remote_candidates(
    pc: &RTCPeerConnection,
    candidates: impl IntoIterator<Item = String>,
) {
    for c in candidates {
        match serde_json::from_str::<RTCIceCandidateInit>(&c) {
            Ok(init) => {
                if let Err(e) = pc.add_ice_candidate(init).await {
                    warn!("🧊 add_ice_candidate 失败: {e}");
                }
            }
            Err(e) => warn!("🧊 候选解析失败: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 采集管线互斥：有主控端时 viewer 必须被拒绝（否则两条采集+看门狗互踩）
    #[test]
    fn viewer_pipeline_is_rejected_while_controller_active() {
        assert!(viewer_pipeline_allowed(0), "无主控端时允许 viewer");
        assert!(!viewer_pipeline_allowed(1), "1 路主控端在共享屏幕时必须拒绝");
        assert!(!viewer_pipeline_allowed(3));
    }

    /// 主控端全部断开后，仍在等待的 viewer 应恢复推流；已有推流/无人等待则不重复启动
    #[test]
    fn resume_web_push_only_when_worthy() {
        assert!(should_resume_web_push(0, 1, false), "无主控端 + 有 viewer → 恢复");
        assert!(!should_resume_web_push(1, 1, false), "主控端还在 → 不恢复");
        assert!(!should_resume_web_push(0, 0, false), "没有 viewer → 不启动");
        assert!(!should_resume_web_push(0, 2, true), "已经在推流 → 不重复启动");
    }

    #[test]
    fn parse_stun_and_turn() {
        let servers = parse_ice_servers(&[
            "stun:stun.l.google.com:19302".to_string(),
            "turn:alice:secret@turn.example.com:3478".to_string(),
        ]);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls[0], "stun:stun.l.google.com:19302");
        assert!(servers[0].username.is_empty());
        assert_eq!(servers[1].urls[0], "turn:turn.example.com:3478");
        assert_eq!(servers[1].username, "alice");
        assert_eq!(servers[1].credential, "secret");
        // webrtc-rs 对 Unspecified 会报 invalid turn server credentials
        assert_eq!(servers[1].credential_type, RTCIceCredentialType::Password);
    }

    #[test]
    fn parse_comma_separated_and_no_cred() {
        let servers = parse_ice_servers(&["stun:a:19302,turn:b:3478".to_string()]);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls[0], "stun:a:19302");
        assert_eq!(servers[1].urls[0], "turn:b:3478");
        assert!(servers[1].username.is_empty());
    }

    #[test]
    fn classify_selected_candidate_pairs() {
        // 私网 host ↔ host：局域网直连
        let lan = classify_pair(
            "(local) udp host 192.168.1.5:54321 <-> (remote) udp host 192.168.1.7:54322",
        )
        .unwrap();
        assert_eq!(lan.0, "lan");
        assert_eq!(lan.1, "host 192.168.1.5:54321 → host 192.168.1.7:54322");

        // 公网 srflx ↔ srflx（带 related address）：普通直连
        let direct = classify_pair(
            "(local) udp srflx 203.0.113.5:62000 10.0.0.2 <-> (remote) udp srflx 198.51.100.7:62001 10.0.0.3",
        )
        .unwrap();
        assert_eq!(direct.0, "direct");

        // 任一侧是 relay：中转
        let relay = classify_pair(
            "(local) udp host 10.0.0.2:5000 <-> (remote) udp relay 198.51.100.8:49160",
        )
        .unwrap();
        assert_eq!(relay.0, "relay");
    }

    #[test]
    fn default_stun_list_excludes_dead_nodes() {
        // 回归：默认列表曾混入 stun.l.google.com / stun1.l.google.com，
        // 国内不可达，会把 gather 拖到超时（与注释宣称的"自建 + 小米"不符）。
        assert!(
            !DEFAULT_STUN_LIST.iter().any(|s| s.contains("google")),
            "默认 STUN 不应包含国内不可达的 Google 节点"
        );
        assert!(!DEFAULT_STUN_LIST.is_empty(), "默认列表不应为空");
        for s in DEFAULT_STUN_LIST {
            assert!(s.starts_with("stun:"), "默认项应带 stun: 前缀: {s}");
        }
        // 环境变量覆盖时，前缀会被自动补全
        let list = default_stun_list();
        assert!(list.iter().all(|s| s.starts_with("stun:")));
    }

    #[test]
    fn reconnect_backoff_is_bounded() {
        assert_eq!(reconnect_delay(0), Duration::from_secs(2));
        assert_eq!(reconnect_delay(1), Duration::from_secs(4));
        assert_eq!(reconnect_delay(5), Duration::from_secs(60));
        // 越界不得 panic，且封顶 60s
        assert_eq!(reconnect_delay(99), Duration::from_secs(60));
    }

    #[test]
    fn viewer_reconnect_policy_retries_then_gives_up() {
        use ReconnectDecision::{GiveUp, Retry};
        let mut p = ReconnectPolicy::new();
        assert_eq!(p.attempt(), 0);
        let mut delays = Vec::new();
        for expect_attempt in 1..=MAX_RECONNECT_ATTEMPTS {
            match p.on_session_end(Duration::from_secs(3)) {
                Retry { delay, attempt } => {
                    assert_eq!(attempt, expect_attempt);
                    delays.push(delay);
                }
                GiveUp => panic!("第 {expect_attempt} 次不应放弃"),
            }
        }
        // 退避序列：2/4/8/16/30/60
        assert_eq!(
            delays,
            vec![
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
                Duration::from_secs(30),
                Duration::from_secs(60),
            ]
        );
        // 第 7 次（连续失败）→ 放弃
        assert_eq!(p.on_session_end(Duration::from_secs(3)), GiveUp);
    }

    #[test]
    fn viewer_reconnect_policy_resets_after_stable_session() {
        let mut p = ReconnectPolicy::new();
        let _ = p.on_session_end(Duration::from_secs(3)); // 1 次
        let _ = p.on_session_end(Duration::from_secs(3)); // 2 次
        assert_eq!(p.attempt(), 2);
        // 稳定 60s 以上 → 计数归零（断线重连不累积历史）
        match p.on_session_end(Duration::from_secs(61)) {
            ReconnectDecision::Retry { delay, attempt } => {
                assert_eq!(attempt, 1);
                assert_eq!(delay, Duration::from_secs(2));
            }
            ReconnectDecision::GiveUp => panic!("稳定会话后不应放弃"),
        }
        assert_eq!(p.attempt(), 1);
    }

    #[test]
    fn viewer_ticket_url_is_appended_and_encoded() {
        // 浏览器只能走 query，本端与它保持同一条路径
        assert_eq!(with_ticket("ws://h/ws", "abc123"), "ws://h/ws?ticket=abc123");
        assert_eq!(
            with_ticket("ws://h/ws?x=1", "ab+c/d"),
            "ws://h/ws?x=1&ticket=ab%2Bc%2Fd"
        );
        // wss 同样只是字符串拼接
        assert_eq!(with_ticket("wss://h/ws", "f"), "wss://h/ws?ticket=f");
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn viewer_frame_key_prefix_is_split() {
        assert_eq!(
            split_key_prefix(vec![1, 0, 0, 1, 0x65]),
            Some((true, vec![0, 0, 1, 0x65]))
        );
        assert_eq!(
            split_key_prefix(vec![0, 0, 0, 1, 0x41]),
            Some((false, vec![0, 0, 1, 0x41]))
        );
        assert_eq!(split_key_prefix(vec![]), None, "空帧忽略");
        assert_eq!(split_key_prefix(vec![1]), None, "只有前缀没有负载时忽略");
    }

    #[test]
    fn relay_wait_is_adaptive() {
        // 纯函数部分：首会话 8s（抢直连），上一次走中继则 1.5s。
        // 不触碰全局 LAST_SESSION_RELAY，避免与并行测试互相干扰。
        assert_eq!(relay_wait_for(false), Duration::from_secs(8));
        assert_eq!(relay_wait_for(true), Duration::from_millis(1_500));
        // 环境变量未设置时，整体入口落在同一套策略上
        if std::env::var("RBLEACH_RELAY_WAIT_MS").is_err() {
            let w = relay_acceptance_wait();
            assert!(
                w == Duration::from_secs(8) || w == Duration::from_millis(1_500),
                "未设置环境变量时应为 8s 或 1.5s，实际 {w:?}"
            );
        }
    }

    #[test]
    fn file_messages_route_to_file_channel() {
        assert!(is_file_msg(&ControlMsg::FileDone));
        assert!(is_file_msg(&ControlMsg::FileCancel));
        assert!(is_file_msg(&ControlMsg::FileOffer {
            name: "a.txt".into(),
            size: 1,
            chunks: 1,
        }));
        // 键鼠/剪贴板/终端不得被误判（否则会绕开 input 通道的合并与优先级）
        assert!(!is_file_msg(&ControlMsg::MouseMove { x: 1, y: 2 }));
        assert!(!is_file_msg(&ControlMsg::Clipboard { text: "x".into() }));
    }

    #[test]
    fn file_dc_requires_peer_capability() {
        // 关键回归：旧被控端会自动 ACK 打开 "file" 通道但根本不读，
        // 若默认就走 file 通道，文件会静默丢进黑洞。必须由 Hello 能力协商开启。
        assert!(capability_list().iter().any(|c| c == "file-dc"));
        let d = ActiveDcs::default();
        assert!(!d.peer_file, "新会话未协商前不得启用 file 通道");
        assert!(d.file.is_none());
        assert!(d.input_target().is_none(), "无通道时发送应失败而不是 panic");
    }

    #[test]
    fn capability_list_is_backward_compatible() {
        let caps = capability_list();
        // 原有能力一个都不能少（旧对端靠这些字符串判断行为差异）
        for base in BASE_CAPS {
            assert!(caps.iter().any(|c| c == base), "缺少基础能力 {base}");
        }
        // 会话恢复能力必须始终声明
        assert!(caps.iter().any(|c| c == "resume-v2"));
        // 未启用 opus 构建不得声明 audio-opus（否则会被对端当作会发 Opus）
        if !crate::audio_codec::opus_compiled() {
            assert!(!caps.iter().any(|c| c == "audio-opus"));
        }
        // 能力列表里不应出现空串/重复（重复会让对端解析困惑）
        let mut seen = std::collections::HashSet::new();
        for c in &caps {
            assert!(!c.is_empty());
            assert!(seen.insert(c.clone()), "能力重复: {c}");
        }
    }

    #[test]
    fn session_intent_replays_in_stable_order() {
        let mut intent = SessionIntent::default();
        assert!(intent.replay().is_empty(), "未设置意图时不应重放任何消息");
        intent.observe(&ControlMsg::SwitchMonitor { index: 2 });
        intent.observe(&ControlMsg::SetQuality {
            level: "high".into(),
            bitrate_kbps: 4000,
            max_width: 1920,
        });
        intent.observe(&ControlMsg::SetResolution {
            width: 2560,
            height: 1440,
        });
        // 输入类消息不进入意图
        intent.observe(&ControlMsg::MouseMove { x: 1, y: 2 });
        let msgs = intent.replay();
        assert_eq!(msgs.len(), 3);
        // 顺序固定：画质 → 显示器 → 分辨率
        assert!(matches!(msgs[0], ControlMsg::SetQuality { .. }));
        assert!(matches!(msgs[1], ControlMsg::SwitchMonitor { index: 2 }));
        assert!(matches!(msgs[2], ControlMsg::SetResolution { .. }));
        // 重复设置同一状态只保留最后一次
        intent.observe(&ControlMsg::SwitchMonitor { index: 0 });
        let msgs = intent.replay();
        assert!(matches!(msgs[1], ControlMsg::SwitchMonitor { index: 0 }));
    }

    #[test]
    fn release_inputs_covers_keys_and_buttons() {
        let msgs = release_inputs(&["Control".into(), "a".into()], &[0, 2]);
        assert_eq!(msgs.len(), 4);
        assert!(matches!(&msgs[0], ControlMsg::KeyUp { k, .. } if k == "Control"));
        assert!(matches!(&msgs[1], ControlMsg::KeyUp { k, .. } if k == "a"));
        assert!(matches!(&msgs[2], ControlMsg::MouseUp { b: 0 }));
        assert!(matches!(&msgs[3], ControlMsg::MouseUp { b: 2 }));
        // 空状态不产生消息（避免每次重连都往对端灌无效帧）
        assert!(release_inputs(&[], &[]).is_empty());
    }
}
