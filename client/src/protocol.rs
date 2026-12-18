// 信令协议 + 控制消息协议（client 与 server 共用的定义副本）
use serde::{Deserialize, Serialize};

// ============================================================
// WebSocket 信令（client ↔ server）
// ============================================================
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsMsg {
    Register {
        id: String,
        role: Role,
        pubkey: String,
        /// 主机名（管理端展示用，可选）
        #[serde(default)]
        hostname: Option<String>,
        /// 设备详细信息（被控端 Agent 上报，管理端展示）
        #[serde(default)]
        info: Option<DeviceInfo>,
    },
    Connect {
        target: String,
        /// 局域网直连验证码（仅被控端内嵌迷你信令校验；正式服务器忽略此字段）
        #[serde(default)]
        auth: Option<String>,
    },
    Incoming {
        from: String,
        peer_pubkey: String,
        /// 只读查看/录制连接：服务端识别出 `mode:"record"` 的 ticket（或只读授权）时置 true。
        ///
        /// 被控端收到 `viewer: true` 后，该路会话只发送音视频，**拒绝一切输入/控制**
        /// （仅放行 Ping / MediaFeedback / RequestKeyframe / Hello，见 [`viewer_allows`]）。
        /// `#[serde(default)]`：旧服务端不发该字段 → false，行为与旧版完全一致。
        #[serde(default)]
        viewer: bool,
    },
    /// 服务端 → 被控端：某个 Web 只读查看端发来的控制/反馈消息。
    ///
    /// `payload` 是 ControlMsg 的 JSON 原文（服务端已在转发层做过白名单，
    /// 只会是 `hello` / `ping` / `request_keyframe` / `media_feedback`）。
    ViewerControl {
        viewer: String,
        session_id: String,
        payload: String,
    },
    /// 被控端 → 服务端：转发给 Web 查看端的 ControlMsg JSON。
    ///
    /// `viewer` 为空表示推给该设备当前所有 viewer（服务端按 `t` 再做一次白名单）。
    ViewerPayload {
        #[serde(default)]
        viewer: String,
        payload: String,
    },
    /// 服务端 → 被控端：某个 viewer 已断开（最后一个断开时可停编码）。
    ViewerLeft {
        viewer: String,
        #[serde(default)]
        reason: String,
    },
    /// 注册成功后下发的 TURN 临时凭据（TURN REST）
    Turn {
        urls: Vec<String>,
        username: String,
        credential: String,
        ttl: u64,
    },
    Sdp {
        to: String,
        #[serde(with = "serde_sdp")]
        data: Vec<u8>,
        kind: SdpKind,
        /// 发送方对 data 的 ed25519 签名（TOFU 验签用）
        #[serde(default)]
        sig: Option<String>,
    },
    Ice {
        to: String,
        candidates: Vec<String>,
    },
    SessionEnd {
        peer: String,
        reason: String,
    },
    Keepalive,
    /// 心跳：客户端周期性上报，服务端据此刷新 last_seen
    /// `busy` = 当前是否有主控端连接
    Heartbeat {
        #[serde(default)]
        busy: bool,
    },
    Evict {
        peer: String,
        reason: String,
    },
    Error {
        code: String,
        message: String,
    },
    /// 管理端 → 被控端：紧急控制指令（绕过会话层，单独线程执行）
    /// action: restart / shutdown / unlock / reload / disconnect
    Emergency {
        action: String,
        #[serde(default)]
        delay_secs: u32,
    },
    EmergencyAck {
        action: String,
        ok: bool,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Controller,
    Controlled,
}

/// 设备信息（被控端 Agent 注册/心跳时上报，全部可选以兼容旧客户端）
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DeviceInfo {
    #[serde(default)]
    pub hostname: Option<String>,
    /// 设备型号（厂商 + 机型）
    #[serde(default)]
    pub model: Option<String>,
    /// 操作系统版本
    #[serde(default)]
    pub os: Option<String>,
    /// CPU 型号
    #[serde(default)]
    pub cpu: Option<String>,
    /// 物理内存（MB）
    #[serde(default)]
    pub memory_mb: Option<u64>,
    /// 磁盘总容量（GB）
    #[serde(default)]
    pub storage_gb: Option<u64>,
    /// 公网 IP（由 Agent 通过 IP 定位服务获取）
    #[serde(default)]
    pub ip: Option<String>,
    /// 地区（国家/省/市）
    #[serde(default)]
    pub region: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SdpKind {
    Offer,
    Answer,
}

mod serde_sdp {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S>(v: &Vec<u8>, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        s.serialize_str(&base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            v,
        ))
    }
    pub fn deserialize<'de, D>(d: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(d)?;
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &s)
            .map_err(serde::de::Error::custom)
    }
}

pub fn role_from_str(s: &str) -> Role {
    match s.to_ascii_lowercase().as_str() {
        "controller" => Role::Controller,
        _ => Role::Controlled,
    }
}

// ============================================================
// 控制消息（主控端 → 被控端，DataChannel 文本帧 JSON）
// 视频帧是二进制帧，is_string 区分，零帧头开销
// ============================================================
/// 鼠标按键：0=左 1=右 2=中
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ControlMsg {
    /// 鼠标移动（编码帧坐标，被控端按采集缩放比+显示器原点换算到物理坐标）
    MouseMove {
        x: u32,
        y: u32,
    },
    /// 鼠标移动（虚拟桌面绝对物理坐标，跨显示器拖拽窗口时使用）
    MouseMoveAbs {
        x: i32,
        y: i32,
    },
    MouseDown {
        b: u8,
    },
    MouseUp {
        b: u8,
    },
    /// 滚轮：dy 正=向上
    Wheel {
        dy: i32,
    },
    /// 键盘：k 为单字符（如 "a"）或命名键（Enter/Backspace/Tab/Escape/ArrowUp 等）
    /// mods 为组合键修饰（"Shift"/"Control"/"Alt"/"Meta"），KeyDown 时先按修饰键
    KeyDown {
        k: String,
        #[serde(default)]
        mods: Vec<String>,
    },
    KeyUp {
        k: String,
        #[serde(default)]
        mods: Vec<String>,
    },
    /// 主控端 → 被控端：切换采集的显示器
    SwitchMonitor {
        index: u32,
    },
    /// 被控端 → 主控端：显示器清单（DataChannel 打开后推送）
    Monitors {
        list: Vec<MonitorDesc>,
    },
    /// 双向：剪贴板文本同步（对端剪贴板变化时推送）
    Clipboard {
        text: String,
    },
    /// 被控端 → 主控端：链路统计（状态栏展示 + 码率自适应依据）
    Stats {
        fps: f32,
        kbps: f32,
        buffered: u64,
    },
    /// 文件传输（主控端 → 被控端，文本帧 JSON + base64 分块）
    FileOffer {
        name: String,
        size: u64,
        chunks: u32,
    },
    FileChunk {
        seq: u32,
        data: String,
    },
    FileDone,
    FileCancel,
    /// 主控端 → 被控端：强制刷新画面（重建采集/编码，立即出 IDR）
    Refresh,
    /// 双向：协议版本与能力协商（M1 传输重构）。
    /// 旧端解析失败即忽略，因此可安全地在兼容通道上发送。
    /// `caps` 取值：media-dc / input-dc / rtt-probe / feedback
    Hello {
        #[serde(default)]
        proto: u32,
        #[serde(default)]
        caps: Vec<String>,
    },
    /// 主控端 → 被控端：RTT 探测（ctrl 通道每 1s 一次）
    Ping {
        t_ms: u64,
    },
    /// 被控端 → 主控端：RTT 探测回显（原样回 t_ms）
    Pong {
        t_ms: u64,
    },
    /// 主控端 → 被控端：媒体接收反馈（ctrl 通道每 200ms 一次），
    /// 发送端据此做应用层 AIMD 拥塞控制
    MediaFeedback {
        /// 本窗口收到并成功重组的帧数
        recv_fps: f32,
        /// 本窗口丢弃的整帧数（缺片 / 超时）
        lost_frames: u32,
        /// 有效吞吐（kbps）
        goodput_kbps: f32,
        /// 到达间隔抖动（ms）
        jitter_ms: f32,
        /// ctrl 通道 Ping/Pong 测得的 RTT（ms）
        rtt_ms: f32,
    },
    /// 主控端 → 被控端：请求立即输出关键帧（限流 1 次/秒，由发送端再兜一层）
    RequestKeyframe,
    /// 主控端 → 被控端：自愈重启。soft=true 只重建采集/编码；
    /// soft=false 重启 Agent 进程（画面卡死且软重建无效时使用）
    RestartAgent {
        #[serde(default)]
        soft: bool,
        #[serde(default)]
        reason: String,
    },
    /// 主控端 → 被控端：切换画质档位
    /// level: low（流畅）/ balanced（均衡）/ high（高清）/ custom（自定义码率）
    /// max_width: 编码宽度上限（像素）。0 = 保持不变（旧主控端兼容）；
    /// 1 = 不限制（原画，跟随被控端显示器分辨率）；>=640 = 指定上限
    SetQuality {
        level: String,
        #[serde(default)]
        bitrate_kbps: u32,
        #[serde(default)]
        max_width: u32,
    },
    /// 主控端 → 被控端：修改当前显示器分辨率（0x0 表示恢复原始）
    SetResolution {
        width: u32,
        height: u32,
    },
    /// 主控端 → 被控端：新增 N 块虚拟显示器（依赖被控端已装虚拟屏驱动，如 usbmmidd / IddSampleDriver）
    /// 创建成功后被控端自动推新的 Monitors 清单，主控端重新枚举
    AddVirtualDisplay {
        count: u32,
        #[serde(default = "default_virtual_w")]
        width: u32,
        #[serde(default = "default_virtual_h")]
        height: u32,
    },
    /// 主控端 → 被控端：删除指定 index 的虚拟显示器（索引取自最新 Monitors 清单里 is_virtual=true 的项）
    RemoveVirtualDisplay {
        index: u32,
    },
    /// 主控端 → 被控端：锁定被控端桌面
    Lock,
    /// 主控端 → 被控端：解锁被控端锁屏（密码经加密 DataChannel 传输，被控端不持久化）
    Unlock {
        password: String,
    },
    /// 主控端 → 被控端：重启/关机
    /// action: restart / shutdown
    Power {
        action: String,
        #[serde(default)]
        delay_secs: u32,
    },
    /// 被控端 → 主控端：回传一条状态/日志（增删虚拟屏等异步操作的结果、错误、提示）
    /// level: info / warn / error
    Log {
        level: String,
        msg: String,
    },
    /// 主控端 → 被控端：查询被控端虚拟屏驱动状态；被控端收到后回 DriverStatus
    QueryDriverStatus,
    /// 被控端 → 主控端：虚拟屏驱动状态（响应 QueryDriverStatus 或增删虚拟屏后自动推送）
    DriverStatus {
        /// ROOT\DISPLAY 设备节点是否存在（驱动是否已安装入库）
        has_driver: bool,
        /// 是否有活动的虚拟屏（is_virtual=true 的显示器数量）
        active_count: u32,
        /// 驱动名称/版本（探测到 usbmmidd / iddsampledriver / none）
        driver_kind: String,
        /// 驱动安装指引（has_driver=false 时给用户的操作提示）
        #[serde(default)]
        hint: String,
    },
    /// 主控端 → 被控端：UIA 元素寻址请求（智能体用）。
    /// op: windows / tree / find / invoke / set_value；args 为各操作的参数对象。
    /// 用 id 关联响应，旧被控端解析失败会直接忽略该消息。
    UiRequest {
        id: u64,
        op: String,
        #[serde(default)]
        args: serde_json::Value,
    },
    /// 被控端 → 主控端：UIA 请求响应（ok=true 时 data 为结果，否则 error 为原因）
    UiResponse {
        id: u64,
        ok: bool,
        #[serde(default)]
        data: serde_json::Value,
        #[serde(default)]
        error: String,
    },
}

/// 显示器描述（被控端 → 主控端）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorDesc {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// 是否为虚拟显示器（usbmmidd / IddSampleDriver 间接显示）。
    /// 主控端下拉框显示「💻」标识；虚拟屏上 SetResolution 兼容性更好
    #[serde(default)]
    pub is_virtual: bool,
    /// 该显示器左上角在虚拟桌面中的物理坐标（可为负）。
    /// 主控端据此把 canvas 坐标换算成绝对坐标，实现跨屏拖拽窗口
    #[serde(default)]
    pub origin_x: i32,
    #[serde(default)]
    pub origin_y: i32,
}

fn default_virtual_w() -> u32 {
    1920
}
fn default_virtual_h() -> u32 {
    1080
}

impl ControlMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    pub fn from_json(s: &str) -> Option<Self> {
        serde_json::from_str(s).ok()
    }
}

// ============================================================
// viewer / recorder 只读会话：允许的入站控制消息
// ============================================================
/// viewer（只读查看 / 录制）会话允许的入站控制消息白名单。
///
/// 只有四类：能力协商 `Hello`、保活 `Ping`、媒体接收反馈 `MediaFeedback`、
/// 关键帧请求 `RequestKeyframe`。其余（键鼠、剪贴板、切屏、画质、电源、终端/文件等）
/// 一律拒绝——viewer 绝不能向被控端注入任何输入。
///
/// 纯函数：被控端在 ctrl/input 通道入口处用同一判据做拒绝，便于单测覆盖。
pub fn viewer_allows(m: &ControlMsg) -> bool {
    matches!(
        m,
        ControlMsg::Hello { .. }
            | ControlMsg::Ping { .. }
            | ControlMsg::MediaFeedback { .. }
            | ControlMsg::RequestKeyframe
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_control(m: ControlMsg) {
        let json = m.to_json();
        assert!(!json.is_empty());
        let back = ControlMsg::from_json(&json).expect("反序列化失败");
        // 用 Debug 字符串比较（枚举变体 + 字段全量）
        assert_eq!(format!("{m:?}"), format!("{back:?}"));
    }

    #[test]
    fn control_mouse_move_roundtrip() {
        roundtrip_control(ControlMsg::MouseMove { x: 100, y: 200 });
    }

    #[test]
    fn control_mouse_buttons_roundtrip() {
        roundtrip_control(ControlMsg::MouseDown { b: 0 });
        roundtrip_control(ControlMsg::MouseUp { b: 2 });
        roundtrip_control(ControlMsg::Wheel { dy: -3 });
    }

    #[test]
    fn control_key_with_mods_roundtrip() {
        roundtrip_control(ControlMsg::KeyDown {
            k: "c".into(),
            mods: vec!["Control".into()],
        });
        roundtrip_control(ControlMsg::KeyUp {
            k: "Shift".into(),
            mods: vec![],
        });
    }

    #[test]
    fn control_monitors_roundtrip() {
        roundtrip_control(ControlMsg::Monitors {
            list: vec![MonitorDesc {
                index: 0,
                name: r"\\.\DISPLAY1".into(),
                width: 1920,
                height: 1080,
                primary: true,
                is_virtual: false,
                origin_x: 0,
                origin_y: 0,
            }],
        });
        // 没有 is_virtual/origin 字段的旧 JSON 反序列化应兼容（serde default）
        let json_old =
            r#"{"t":"monitors","list":[{"index":1,"name":"DISPLAY2","width":1920,"height":1080,"primary":false}]}"#;
        let back = ControlMsg::from_json(json_old).expect("旧格式应可反序列化");
        match back {
            ControlMsg::Monitors { list } => assert!(!list[0].is_virtual),
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn control_virtual_display_roundtrip() {
        roundtrip_control(ControlMsg::AddVirtualDisplay {
            count: 2,
            width: 1920,
            height: 1080,
        });
        // 省略 width/height 时应走默认值
        let json_default = r#"{"t":"add_virtual_display","count":1}"#;
        let back = ControlMsg::from_json(json_default).expect("可反序列化");
        match back {
            ControlMsg::AddVirtualDisplay {
                count,
                width,
                height,
            } => {
                assert_eq!(count, 1);
                assert_eq!(width, 1920);
                assert_eq!(height, 1080);
            }
            _ => panic!("unexpected variant"),
        }
        roundtrip_control(ControlMsg::RemoveVirtualDisplay { index: 3 });
    }

    #[test]
    fn control_switch_monitor_roundtrip() {
        roundtrip_control(ControlMsg::SwitchMonitor { index: 1 });
    }

    #[test]
    fn control_stats_roundtrip() {
        roundtrip_control(ControlMsg::Stats {
            fps: 29.97,
            kbps: 4096.5,
            buffered: 16384,
        });
    }

    #[test]
    fn control_file_transfer_roundtrip() {
        roundtrip_control(ControlMsg::FileOffer {
            name: "report.pdf".into(),
            size: 1048576,
            chunks: 64,
        });
        roundtrip_control(ControlMsg::FileChunk {
            seq: 0,
            data: "AAAA".into(),
        });
        roundtrip_control(ControlMsg::FileDone);
        roundtrip_control(ControlMsg::FileCancel);
    }

    #[test]
    fn control_clipboard_roundtrip() {
        roundtrip_control(ControlMsg::Clipboard {
            text: "copied text".into(),
        });
    }

    #[test]
    fn ws_register_roundtrip() {
        let m = WsMsg::Register {
            id: "dev-001".into(),
            role: Role::Controller,
            pubkey: "base64pubkey".into(),
            hostname: Some("laptop".into()),
            info: Some(DeviceInfo {
                memory_mb: Some(16384),
                storage_gb: Some(512),
                ..Default::default()
            }),
        };
        let json = serde_json::to_string(&m).unwrap();
        let back: WsMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(format!("{m:?}"), format!("{back:?}"));
    }

    #[test]
    fn ws_turn_creds_roundtrip() {
        let m = WsMsg::Turn {
            urls: vec!["turn:turn.example.com:3478".into()],
            username: "1730000000".into(),
            credential: "c2VjcmV0".into(),
            ttl: 3600,
        };
        let json = serde_json::to_string(&m).unwrap();
        assert!(json.contains("\"type\":\"turn\""));
        let back: WsMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(format!("{m:?}"), format!("{back:?}"));
    }

    #[test]
    fn ws_sdp_base64_roundtrip() {
        let sdp = b"v=0\r\no=- 123 1 IN IP4 127.0.0.1\r\n";
        let m = WsMsg::Sdp {
            to: "peer".into(),
            data: sdp.to_vec(),
            kind: SdpKind::Offer,
            sig: Some("sig".into()),
        };
        let json = serde_json::to_string(&m).unwrap();
        // data 必须以 base64 字符串形式出现在 JSON 中
        assert!(json.contains("\"data\""));
        let back: WsMsg = serde_json::from_str(&json).unwrap();
        match back {
            WsMsg::Sdp { data, kind, .. } => {
                assert_eq!(data, sdp);
                assert_eq!(kind, SdpKind::Offer);
            }
            _ => panic!("反序列化类型错误"),
        }
    }

    #[test]
    fn ws_session_end_roundtrip() {
        let m = WsMsg::SessionEnd {
            peer: "p".into(),
            reason: "pubkey_mismatch".into(),
        };
        let json = serde_json::to_string(&m).unwrap();
        let back: WsMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(format!("{m:?}"), format!("{back:?}"));
    }

    #[test]
    fn ws_keepalive_roundtrip() {
        let m = WsMsg::Keepalive;
        let json = serde_json::to_string(&m).unwrap();
        let back: WsMsg = serde_json::from_str(&json).unwrap();
        matches!(back, WsMsg::Keepalive);
    }

    #[test]
    fn control_media_proto_roundtrip() {
        roundtrip_control(ControlMsg::Hello {
            proto: 2,
            caps: vec!["media-dc".into(), "input-dc".into()],
        });
        roundtrip_control(ControlMsg::Ping { t_ms: 12345 });
        roundtrip_control(ControlMsg::Pong { t_ms: 12345 });
        roundtrip_control(ControlMsg::MediaFeedback {
            recv_fps: 29.5,
            lost_frames: 2,
            goodput_kbps: 2048.0,
            jitter_ms: 4.2,
            rtt_ms: 88.0,
        });
        roundtrip_control(ControlMsg::RequestKeyframe);
        // 极简 Hello（旧端/未来端字段缺失）也应可解析
        let back = ControlMsg::from_json(r#"{"t":"hello","proto":2}"#).expect("可反序列化");
        match back {
            ControlMsg::Hello { proto, caps } => {
                assert_eq!(proto, 2);
                assert!(caps.is_empty());
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn control_desktop_actions_roundtrip() {
        roundtrip_control(ControlMsg::Refresh);
        roundtrip_control(ControlMsg::RestartAgent {
            soft: false,
            reason: "pipeline stalled".into(),
        });
        // 兼容旧主控端：字段全部可省
        let back = ControlMsg::from_json(r#"{"t":"restart_agent"}"#).expect("可反序列化");
        match back {
            ControlMsg::RestartAgent { soft, reason } => {
                assert!(!soft);
                assert!(reason.is_empty());
            }
            _ => panic!("unexpected variant"),
        }
        roundtrip_control(ControlMsg::SetQuality {
            level: "balanced".into(),
            bitrate_kbps: 2000,
            max_width: 1920,
        });
        // 旧主控端不带 max_width：反序列化后为 0（不改变编码宽度）
        let old_q = ControlMsg::from_json(r#"{"t":"set_quality","level":"high","bitrate_kbps":4000}"#)
            .expect("旧画质消息应可反序列化");
        match old_q {
            ControlMsg::SetQuality { max_width, .. } => assert_eq!(max_width, 0),
            _ => panic!("unexpected variant"),
        }
        roundtrip_control(ControlMsg::SetResolution {
            width: 1920,
            height: 1080,
        });
        roundtrip_control(ControlMsg::Lock);
        roundtrip_control(ControlMsg::Power {
            action: "restart".into(),
            delay_secs: 5,
        });
    }

    #[test]
    fn ws_heartbeat_roundtrip() {
        let m = WsMsg::Heartbeat { busy: true };
        let back: WsMsg = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert!(matches!(back, WsMsg::Heartbeat { busy: true }));
    }

    #[test]
    fn role_from_str_parses() {
        assert_eq!(role_from_str("controller"), Role::Controller);
        assert_eq!(role_from_str("Controller"), Role::Controller);
        assert_eq!(role_from_str("controlled"), Role::Controlled);
        assert_eq!(role_from_str("anything"), Role::Controlled);
    }

    #[test]
    fn incoming_viewer_flag_defaults_false_and_roundtrips() {
        // 旧服务端（不带 viewer）：必须解析成 false，行为与旧版一致
        let old = r#"{"type":"incoming","from":"dev-1","peer_pubkey":"pk"}"#;
        match serde_json::from_str::<WsMsg>(old).expect("旧服务端消息应可解析") {
            WsMsg::Incoming { viewer, .. } => assert!(!viewer, "缺省必须是普通控制端"),
            _ => panic!("unexpected variant"),
        }
        // 新服务端：viewer=true 原样保留
        let new = r#"{"type":"incoming","from":"dev-1","peer_pubkey":"pk","viewer":true}"#;
        match serde_json::from_str::<WsMsg>(new).expect("新服务端消息应可解析") {
            WsMsg::Incoming { viewer, .. } => assert!(viewer),
            _ => panic!("unexpected variant"),
        }
        // 序列化时 viewer=false 也不得丢字段（服务端/被控端两端一致）
        let m = WsMsg::Incoming {
            from: "dev-1".into(),
            peer_pubkey: "pk".into(),
            viewer: true,
        };
        let json = serde_json::to_string(&m).unwrap();
        assert!(json.contains("\"viewer\":true"), "viewer 字段必须出现在 JSON 中: {json}");
    }

    #[test]
    fn viewer_ws_messages_match_server_contract() {
        // 服务端 → 被控端：viewer 的控制消息（payload 是 ControlMsg JSON 原文）
        let ctl = r#"{"type":"viewer_control","viewer":"v1a2b3c4d5e6f","session_id":"s1","payload":"{\"t\":\"ping\",\"t_ms\":7}"}"#;
        match serde_json::from_str::<WsMsg>(ctl).expect("viewer_control 应可解析") {
            WsMsg::ViewerControl {
                viewer,
                session_id,
                payload,
            } => {
                assert_eq!(viewer, "v1a2b3c4d5e6f");
                assert_eq!(session_id, "s1");
                assert!(matches!(
                    serde_json::from_str::<ControlMsg>(&payload).unwrap(),
                    ControlMsg::Ping { t_ms: 7 }
                ));
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        // 被控端 → 服务端：viewer=空表示广播给所有 viewer
        let p = WsMsg::ViewerPayload {
            viewer: String::new(),
            payload: r#"{"t":"stats","fps":30.0,"kbps":1500.0,"buffered":0}"#.into(),
        };
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(
            json,
            r#"{"type":"viewer_payload","viewer":"","payload":"{\"t\":\"stats\",\"fps\":30.0,\"kbps\":1500.0,\"buffered\":0}"}"#
        );
        // 服务端省略 viewer 字段时也要能解析
        let no_viewer = r#"{"type":"viewer_payload","payload":"{\"t\":\"pong\"}"}"#;
        match serde_json::from_str::<WsMsg>(no_viewer).expect("缺省 viewer 应可解析") {
            WsMsg::ViewerPayload { viewer, .. } => assert!(viewer.is_empty()),
            other => panic!("unexpected variant: {other:?}"),
        }
        // viewer 断开
        let left = r#"{"type":"viewer_left","viewer":"v1","reason":"closed"}"#;
        match serde_json::from_str::<WsMsg>(left).expect("viewer_left 应可解析") {
            WsMsg::ViewerLeft { viewer, reason } => {
                assert_eq!(viewer, "v1");
                assert_eq!(reason, "closed");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn viewer_rejects_every_input_and_control_message() {
        // —— 必须放行：只读会话的保活/反馈/关键帧/能力协商 ——
        for ok in [
            ControlMsg::Hello {
                proto: 2,
                caps: vec!["media-dc".into()],
            },
            ControlMsg::Ping { t_ms: 1 },
            ControlMsg::MediaFeedback {
                recv_fps: 30.0,
                lost_frames: 0,
                goodput_kbps: 2000.0,
                jitter_ms: 1.0,
                rtt_ms: 20.0,
            },
            ControlMsg::RequestKeyframe,
        ] {
            assert!(viewer_allows(&ok), "viewer 应放行 {ok:?}");
        }

        // —— 必须拒绝：输入注入 ——
        for bad in [
            ControlMsg::MouseMove { x: 1, y: 1 },
            ControlMsg::MouseMoveAbs { x: 1, y: 1 },
            ControlMsg::MouseDown { b: 0 },
            ControlMsg::MouseUp { b: 0 },
            ControlMsg::Wheel { dy: 1 },
            ControlMsg::KeyDown {
                k: "a".into(),
                mods: vec![],
            },
            ControlMsg::KeyUp {
                k: "a".into(),
                mods: vec![],
            },
            ControlMsg::Clipboard { text: "x".into() },
            // —— 必须拒绝：会话/设备控制 ——
            ControlMsg::SwitchMonitor { index: 1 },
            ControlMsg::Refresh,
            ControlMsg::SetQuality {
                level: "high".into(),
                bitrate_kbps: 4000,
                max_width: 1920,
            },
            ControlMsg::SetResolution {
                width: 1280,
                height: 720,
            },
            ControlMsg::Lock,
            ControlMsg::Unlock {
                password: "pw".into(),
            },
            ControlMsg::Power {
                action: "shutdown".into(),
                delay_secs: 0,
            },
            ControlMsg::RestartAgent {
                soft: false,
                reason: "x".into(),
            },
            ControlMsg::AddVirtualDisplay {
                count: 1,
                width: 1920,
                height: 1080,
            },
            ControlMsg::RemoveVirtualDisplay { index: 0 },
            ControlMsg::FileOffer {
                name: "a".into(),
                size: 1,
                chunks: 1,
            },
            ControlMsg::FileChunk {
                seq: 0,
                data: "AA".into(),
            },
            ControlMsg::FileDone,
            ControlMsg::FileCancel,
        ] {
            assert!(!viewer_allows(&bad), "viewer 必须拒绝 {bad:?}");
        }
    }
}
