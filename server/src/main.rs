use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use axum::body::Body;
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use clap::Parser;
use hmac::{Hmac, Mac};
use parking_lot::{Mutex, RwLock};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tracing::{error, info, warn};

// ============================================================
// CLI
// ============================================================
#[derive(Debug, Parser)]
#[command(name = "rebleach-server", about = "Rebleach 信令 + 策略三合一服务")]
struct Cli {
    #[arg(long, default_value = "0.0.0.0:8088")]
    addr: String,

    #[arg(long, default_value = "./rebleach.db")]
    db: String,

    /// 管理端 Basic Auth 用户名
    #[arg(long, default_value = "admin")]
    admin_user: String,
    /// 管理端 Basic Auth 口令。建议用环境变量 REBLEACH_ADMIN_PASS 注入，
    /// 避免出现在 ps / systemd unit / shell history 里
    #[arg(long, default_value = "admin", env = "REBLEACH_ADMIN_PASS")]
    admin_pass: String,

    /// 出包中心目录（安装包产物放这里，管理端可下载）
    #[arg(long, default_value = "./packages")]
    packages_dir: String,

    /// TURN 服务器地址（如 turn:turn.example.com:3478），留空则不下发 TURN 凭据
    #[arg(long, default_value = "")]
    turn_url: String,

    /// coturn 的 static-auth-secret，用于签发临时凭据（TURN REST）。
    /// 建议用环境变量 REBLEACH_TURN_SECRET 注入，避免留在进程命令行里
    #[arg(long, default_value = "", env = "REBLEACH_TURN_SECRET")]
    turn_secret: String,

    /// 临时凭据有效期（秒）。只覆盖单次建连，不覆盖整个会话，故默认压到 10 分钟
    #[arg(long, default_value_t = 600)]
    turn_ttl: u64,

    /// 对外可访问地址（如 https://signal.example.com 或 wss://signal.example.com/ws）。
    /// 用于生成一键安装脚本与下发配置；留空则按请求 Host / X-Forwarded-Proto 推导
    #[arg(long, default_value = "")]
    public_url: String,

    /// 全局最大同时在线 WebSocket 连接数，超出直接返回 503
    #[arg(long, default_value_t = 10_000)]
    max_clients: usize,

    /// 单个客户端出站队列容量（消息条数）。队列满说明对端消费过慢，消息会被丢弃并计数
    #[arg(long, default_value_t = 256)]
    ws_queue: usize,

    /// WebSocket 单帧 / 单消息大小上限（字节）
    #[arg(long, default_value_t = 262_144)]
    ws_max_frame: usize,

    /// 每个来源 IP 每分钟允许的设备注册（Register）次数，0 表示不限制
    #[arg(long, default_value_t = 60)]
    register_per_min: u32,

    /// 在线状态（last_seen/busy）批量落库间隔（毫秒）
    #[arg(long, default_value_t = 5_000)]
    presence_flush_ms: u64,

    /// 允许使用默认管理员口令（admin/admin）启动，仅限本地开发
    #[arg(long)]
    allow_insecure_defaults: bool,

    /// AI 审计接收端 Bearer token。留空则端点关闭（请求返回 503）。
    /// 建议用环境变量 REBLEACH_AI_AUDIT_TOKEN 注入，避免留在进程命令行里
    #[arg(
        long,
        default_value = "",
        env = "REBLEACH_AI_AUDIT_TOKEN",
        hide_env_values = true
    )]
    ai_audit_token: String,

    /// AI 审计单批最大事件数，超出返回 413
    #[arg(long, default_value_t = 500)]
    ai_audit_max_batch: usize,

    /// AI 审计请求体字节上限，超出返回 413
    #[arg(long, default_value_t = 2 * 1024 * 1024)]
    ai_audit_max_body: usize,
}

// ============================================================
// 信令协议（客户端 ↔ 服务器 WebSocket JSON）
// ============================================================
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsMsg {
    /// 设备上线注册：client → server
    Register {
        id: String,
        role: Role,
        pubkey: String,
        /// 主机名（可选，管理端展示用）
        #[serde(default)]
        hostname: Option<String>,
        /// 设备详细信息（被控端 Agent 上报）
        #[serde(default)]
        info: Option<DeviceInfo>,
    },
    /// A 请求连接 B：controller → server
    Connect {
        target: String,
    },
    /// 注册成功后下发 TURN 临时凭据：server → client
    Turn {
        urls: Vec<String>,
        username: String,
        credential: String,
        /// 凭据有效期（秒）
        ttl: u64,
    },
    /// 服务器转发给被控端：server → controlled
    Incoming {
        from: String,
        peer_pubkey: String,
        /// true = 该 from 是 Web 只读查看端（viewer/recorder），不是 WebRTC 主控端。
        /// 旧 Agent 反序列化时忽略该字段，行为不变。
        #[serde(default)]
        viewer: bool,
    },
    /// 服务端 → 被控端：某 viewer 发来的控制/反馈消息（payload 为 ControlMsg JSON 原文）
    ViewerControl {
        viewer: String,
        session_id: String,
        payload: String,
    },
    /// 被控端 → 服务端：把一条 ControlMsg JSON 转发给 viewer
    /// `viewer` 为空表示推给该设备当前所有 viewer
    ViewerPayload {
        #[serde(default)]
        viewer: String,
        payload: String,
    },
    /// 服务端 → 被控端：viewer 连接已断开（Agent 可据此停止编码）
    ViewerLeft {
        viewer: String,
        reason: String,
    },
    /// SDP offer/answer：两端互发，服务器只做 relay + policy 校验
    Sdp {
        to: String,
        #[serde(with = "serde_sdp")]
        data: Vec<u8>,
        kind: SdpKind,
        /// 发送方对 data 的 ed25519 签名，relay 时原样透传
        #[serde(default)]
        sig: Option<String>,
    },
    /// ICE 候选：两端互发
    Ice {
        to: String,
        candidates: Vec<String>,
    },
    /// 会话结束
    SessionEnd {
        peer: String,
        reason: String,
    },
    /// 心跳（旧客户端）/ 兼容保留
    Keepalive,
    /// 心跳：busy = 当前是否有主控端连接
    Heartbeat {
        #[serde(default)]
        busy: bool,
    },
    /// 服务器主动关闭（策略撤销 / 窗口到期）
    Evict {
        peer: String,
        reason: String,
    },
    /// 错误
    Error {
        code: String,
        message: String,
    },
    /// 管理端 → 被控端：紧急控制指令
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DeviceInfo {
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    os: Option<String>,
    #[serde(default)]
    cpu: Option<String>,
    #[serde(default)]
    memory_mb: Option<u64>,
    #[serde(default)]
    storage_gb: Option<u64>,
    #[serde(default)]
    ip: Option<String>,
    #[serde(default)]
    region: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Role {
    Controller,
    Controlled,
}

impl Role {
    fn from_str_lossy(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "controller" | "controlled" => serde_json::from_str::<Role>(&format!("\"{s}\"")).ok(),
            _ => None,
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Role::Controller => "controller",
            Role::Controlled => "controlled",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SdpKind {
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

// ============================================================
// 设备在线表
// ============================================================
#[derive(Debug)]
struct ClientSlot {
    /// 反向通道：服务器→客户端
    tx: mpsc::Sender<WsMsg>,
    role: Role,
    pubkey: String,
    connected_at: u64,
}

type ClientMap = RwLock<HashMap<String, Arc<ClientSlot>>>;

/// 服务端 → viewer 的下行帧：媒体走二进制，控制走文本 JSON
#[derive(Debug)]
enum DownFrame {
    Json(String),
    Media(Vec<u8>),
}

/// 一个已通过票据校验的 Web 查看端连接（会话/租户等元数据留在 ViewerCtx 里，
/// 注册表只保留扇出必需的 id 与出站队列）
#[derive(Debug)]
struct ViewerSlot {
    id: String,
    tx: mpsc::Sender<DownFrame>,
}

impl ViewerSlot {
    /// 只投递不阻塞：viewer 消费过慢就丢帧并计数（媒体可丢，信令不可阻塞）
    fn push(&self, state: &AppState, frame: DownFrame) -> bool {
        match self.tx.try_send(frame) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                state
                    .rt
                    .counters
                    .media_frames_dropped
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }
}

/// viewer 注册表：device_id → (viewer_id → slot)。媒体以设备为粒度扇出。
type ViewerMap = RwLock<HashMap<String, HashMap<String, Arc<ViewerSlot>>>>;

// ============================================================
// 运行时：限额、计数器、在线状态缓存
// ============================================================
#[derive(Debug, Clone, Copy)]
struct Limits {
    max_clients: usize,
    ws_queue: usize,
    ws_max_frame: usize,
    register_per_min: u32,
    presence_flush_ms: u64,
}

/// 进程内计数器，暴露到 `/api/v1/status` 与停机日志
#[derive(Debug, Default)]
struct Counters {
    ws_accepted: AtomicU64,
    ws_rejected: AtomicU64,
    register_rate_limited: AtomicU64,
    outbound_dropped: AtomicU64,
    audit_failures: AtomicU64,
    audit_throttled: AtomicU64,
    session_end_blocked: AtomicU64,
    db_errors: AtomicU64,
    ai_audit_accepted: AtomicU64,
    ai_audit_duplicates: AtomicU64,
    ai_audit_rejected: AtomicU64,
    /// viewer 票据校验失败（无效/一次性已用/过期/会话已结束/设备离线）
    viewer_ticket_rejected: AtomicU64,
    /// viewer 已注册（成功建立只读会话）
    viewer_joined: AtomicU64,
    /// viewer 越权消息被转发层拒绝（input/control/二进制上行等）
    viewer_messages_blocked: AtomicU64,
    /// 已向 viewer 扇出的媒体帧数
    media_frames_forwarded: AtomicU64,
    /// viewer 出站队列满而丢弃的帧数
    media_frames_dropped: AtomicU64,
}

/// 待落库的在线状态：心跳只改内存，后台任务批量提交（一次事务一次 fsync）
#[derive(Debug, Default)]
struct Presence {
    dirty: HashMap<String, PresenceEntry>,
}

impl Presence {
    /// 读取某个设备的最新在线状态（含尚未落库的部分）
    fn peek(&self, id: &str) -> Option<PresenceEntry> {
        self.dirty.get(id).copied()
    }
}

#[derive(Debug, Clone, Copy)]
struct PresenceEntry {
    last_seen: u64,
    /// None = 本次只刷新 last_seen，不改动 busy
    busy: Option<bool>,
}

#[derive(Debug)]
struct Runtime {
    started_at: u64,
    limits: Limits,
    counters: Counters,
    active_conns: Arc<AtomicUsize>,
    presence: Mutex<Presence>,
    /// 每 IP 的注册滑动窗口：(窗口起始秒, 窗口内计数)
    reg_rate: Mutex<HashMap<String, (u64, u32)>>,
    /// 高频拒绝事件的审计节流：(event|actor|peer) → 上次落库时刻
    audit_gate: Mutex<HashMap<String, Instant>>,
}

impl Runtime {
    fn new(limits: Limits) -> Self {
        Self {
            started_at: now_epoch(),
            limits,
            counters: Counters::default(),
            active_conns: Arc::new(AtomicUsize::new(0)),
            presence: Mutex::new(Presence::default()),
            reg_rate: Mutex::new(HashMap::new()),
            audit_gate: Mutex::new(HashMap::new()),
        }
    }
}

#[derive(Debug, Clone)]
struct AppState {
    db: Arc<Mutex<Connection>>,
    clients: Arc<ClientMap>,
    /// Web viewer/recorder 注册表（按设备扇出媒体）
    viewers: Arc<ViewerMap>,
    admin: Arc<(String, String)>,
    packages_dir: Arc<String>,
    /// (TURN 地址, static-auth-secret, 有效期秒)；secret 为空表示不下发
    turn: Arc<(String, String, u64)>,
    /// 对外地址（可空，空则按请求头推导）
    public_url: Arc<String>,
    rt: Arc<Runtime>,
    /// AI 审计接收端配置（token 为空表示端点关闭）
    ai: Arc<AiAuditConfig>,
}

/// AI 审计接收端配置。token 不进 Debug 输出，避免被 `{:?}` 意外写进日志。
#[derive(Clone)]
struct AiAuditConfig {
    token: String,
    max_batch: usize,
    max_body: usize,
}

impl AiAuditConfig {
    fn enabled(&self) -> bool {
        !self.token.is_empty()
    }
}

impl std::fmt::Debug for AiAuditConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiAuditConfig")
            .field("enabled", &self.enabled())
            .field("token", &if self.enabled() { "<redacted>" } else { "" })
            .field("max_batch", &self.max_batch)
            .field("max_body", &self.max_body)
            .finish()
    }
}

/// 在阻塞线程池中执行数据库操作。
///
/// SQLite 是同步阻塞 API，直接在 async 任务里调用会把 tokio worker 卡住：心跳/信令
/// 高峰期会连带拖慢 `/health` 与其它会话。这里统一走 `spawn_blocking`，让 worker
/// 线程只负责调度。闭包内 panic 会传播为任务 panic（与直接调用行为一致）。
async fn db_op<T, F>(state: &AppState, f: F) -> T
where
    F: FnOnce(&mut Connection) -> T + Send + 'static,
    T: Send + 'static,
{
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || {
        let mut conn = db.lock();
        f(&mut conn)
    })
    .await
    {
        Ok(v) => v,
        Err(e) => {
            error!("数据库任务异常终止: {e}");
            panic!("database task aborted: {e}");
        }
    }
}


impl AppState {
    /// 按 TURN REST 规范签发临时凭据：username=过期时间戳，password=HMAC-SHA1(secret, username)
    fn turn_credentials(&self) -> Option<WsMsg> {
        let (url, secret, ttl) = self.turn.as_ref();
        if url.is_empty() || secret.is_empty() {
            return None;
        }
        let username = format!("{}", now_epoch() + ttl);
        let credential = turn_password(secret, &username);
        Some(WsMsg::Turn {
            urls: vec![url.clone()],
            username,
            credential,
            ttl: *ttl,
        })
    }
}

/// HMAC-SHA1 后 base64 —— coturn 的 use-auth-secret 校验方式
fn turn_password(secret: &str, username: &str) -> String {
    type HmacSha1 = Hmac<Sha1>;
    let mut mac = HmacSha1::new_from_slice(secret.as_bytes()).expect("HMAC 支持任意长度密钥");
    mac.update(username.as_bytes());
    base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        mac.finalize().into_bytes(),
    )
}

// ============================================================
// 策略引擎（SQLite）
// ============================================================
fn db_init(conn: &Connection) -> Result<()> {
    // WAL + NORMAL：写吞吐数量级提升（默认 DELETE/FULL 每行一次 fsync，实测约 400 次/秒），
    // 同时仍保证进程崩溃后的原子性与一致性。注意 WAL 会额外产生 -wal/-shm 文件，
    // 备份需使用 `sqlite3 .backup`（见 README 部署说明）。
    let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        info!("SQLite journal_mode={mode}（内存库或文件系统不支持 WAL，功能不受影响）");
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "wal_autocheckpoint", 1000)?;
    conn.busy_timeout(Duration::from_secs(5))?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS devices (
            id TEXT PRIMARY KEY,
            role TEXT NOT NULL,
            pubkey TEXT,
            hostname TEXT,
            model TEXT,
            os TEXT,
            cpu TEXT,
            memory_mb INTEGER,
            storage_gb INTEGER,
            ip TEXT,
            region TEXT,
            busy INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER,
            last_seen INTEGER,
            tenant_id TEXT NOT NULL DEFAULT 'default',
            fleet_id INTEGER
        );
        CREATE TABLE IF NOT EXISTS grants (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            controller_id TEXT NOT NULL,
            controlled_id TEXT NOT NULL,
            start_at INTEGER NOT NULL,
            end_at INTEGER NOT NULL,
            revoked INTEGER NOT NULL DEFAULT 0,
            note TEXT,
            created_at INTEGER,
            tenant_id TEXT NOT NULL DEFAULT 'default',
            CHECK (start_at < end_at)
        );
        CREATE INDEX IF NOT EXISTS idx_grants_pair
            ON grants(controller_id, controlled_id);
        -- 到期扫描任务每秒查询 revoked=0 AND end_at<=now，必须走索引
        CREATE INDEX IF NOT EXISTS idx_grants_end
            ON grants(revoked, end_at);
        CREATE TABLE IF NOT EXISTS audit (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            event TEXT NOT NULL,
            actor TEXT,
            peer TEXT,
            detail TEXT,
            tenant_id TEXT NOT NULL DEFAULT 'default'
        );
        CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit(ts);
        -- 一次性安装令牌：默认 15 分钟、单次使用。
        -- 明文入库是可接受的简化（短 TTL + 单次消费 + 仅管理员可创建）
        CREATE TABLE IF NOT EXISTS enroll_tokens (
            token TEXT PRIMARY KEY,
            note TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            max_uses INTEGER NOT NULL DEFAULT 1,
            used_count INTEGER NOT NULL DEFAULT 0,
            used_at INTEGER,
            used_ip TEXT,
            tenant_id TEXT NOT NULL DEFAULT 'default'
        );
        -- 操作员 SSH 公钥：按 controller_id 归属，下发时只按有效 grant 过滤
        CREATE TABLE IF NOT EXISTS ssh_keys (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            controller_id TEXT NOT NULL,
            pubkey TEXT NOT NULL,
            comment TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            revoked INTEGER NOT NULL DEFAULT 0,
            tenant_id TEXT NOT NULL DEFAULT 'default'
        );
        CREATE INDEX IF NOT EXISTS idx_ssh_keys_ctrl ON ssh_keys(controller_id);

        -- AI 审计接收端：按 (stream_id, seq) 唯一，承接连绵的 hash 链
        CREATE TABLE IF NOT EXISTS ai_audit(
            stream_id   TEXT NOT NULL,
            seq         INTEGER NOT NULL,
            ts          INTEGER NOT NULL,
            prev_hash   TEXT NOT NULL,
            hash        TEXT NOT NULL,
            kind        TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            received_at INTEGER NOT NULL,
            tenant_id TEXT NOT NULL DEFAULT 'default',
            PRIMARY KEY(stream_id, seq)
        );
        CREATE INDEX IF NOT EXISTS idx_ai_audit_hash ON ai_audit(stream_id, hash);",
    )?;
    // Phase 1 平台骨架：租户 / 设备编队 / 会话 / 会话票据 / API token。
    // 全部落在同一个 SQLite 文件里（共享表 + 应用层强制 tenant_id 过滤），
    // 不引入 PG/RLS，便于单实例平滑升级。
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS tenants (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'active',
            policy_json TEXT NOT NULL DEFAULT '{}',
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS fleets (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant_id TEXT NOT NULL,
            name TEXT NOT NULL,
            parent_id INTEGER,
            policy_json TEXT NOT NULL DEFAULT '{}',
            created_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_fleets_tenant ON fleets(tenant_id);
        CREATE INDEX IF NOT EXISTS idx_fleets_parent ON fleets(tenant_id, parent_id);
        -- 会话：Connect 成功时自动登记，SessionEnd 时置 ended
        CREATE TABLE IF NOT EXISTS sessions (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            controller_id TEXT,
            kind TEXT NOT NULL DEFAULT 'webrtc',
            state TEXT NOT NULL DEFAULT 'active',
            policy_snapshot TEXT NOT NULL DEFAULT '{}',
            created_at INTEGER NOT NULL,
            ended_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_sessions_tenant ON sessions(tenant_id, device_id);
        CREATE INDEX IF NOT EXISTS idx_sessions_state ON sessions(state, created_at);
        -- 一次性会话票据：只存 SHA-256 摘要，30s TTL，单次消费
        CREATE TABLE IF NOT EXISTS session_tickets (
            token_hash TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            tenant_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            subject TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            consumed_at INTEGER,
            mode TEXT NOT NULL DEFAULT 'view'
        );
        CREATE INDEX IF NOT EXISTS idx_session_tickets_session
            ON session_tickets(session_id);
        -- 管理 API token：rbt_<id>_<secret>，只存 hash，支持 scopes/过期/撤销
        CREATE TABLE IF NOT EXISTS api_tokens (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            name TEXT NOT NULL DEFAULT '',
            token_hash TEXT NOT NULL UNIQUE,
            role TEXT NOT NULL DEFAULT 'viewer',
            scopes TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            expires_at INTEGER,
            revoked INTEGER NOT NULL DEFAULT 0,
            last_used_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_api_tokens_tenant ON api_tokens(tenant_id);",
    )?;
    // 旧库升级：SQLite 的 ADD COLUMN 不支持 IF NOT EXISTS，按 PRAGMA 结果补齐。
    // tenant_id 一律带 DEFAULT 'default'，历史数据自动归入 default 租户。
    let existing = table_columns(conn, "devices");
    for (col, ty) in [
        ("model", "TEXT"),
        ("os", "TEXT"),
        ("cpu", "TEXT"),
        ("memory_mb", "INTEGER"),
        ("storage_gb", "INTEGER"),
        ("ip", "TEXT"),
        ("region", "TEXT"),
        ("busy", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !existing.contains(col) {
            conn.execute(&format!("ALTER TABLE devices ADD COLUMN {col} {ty}"), [])?;
        }
    }
    ensure_column(conn, "devices", "tenant_id", "TEXT NOT NULL DEFAULT 'default'")?;
    ensure_column(conn, "devices", "fleet_id", "INTEGER")?;
    // Phase 2：票据用途（view / record）。旧票据一律按 view 处理。
    ensure_column(conn, "session_tickets", "mode", "TEXT NOT NULL DEFAULT 'view'")?;
    for table in [
        "grants",
        "audit",
        "enroll_tokens",
        "ssh_keys",
        "ai_audit",
    ] {
        ensure_column(conn, table, "tenant_id", "TEXT NOT NULL DEFAULT 'default'")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_devices_tenant ON devices(tenant_id);
         CREATE INDEX IF NOT EXISTS idx_devices_fleet ON devices(tenant_id, fleet_id);
         CREATE INDEX IF NOT EXISTS idx_grants_tenant ON grants(tenant_id, controller_id);
         CREATE INDEX IF NOT EXISTS idx_audit_tenant ON audit(tenant_id, ts);
         CREATE INDEX IF NOT EXISTS idx_enroll_tokens_tenant ON enroll_tokens(tenant_id);
         CREATE INDEX IF NOT EXISTS idx_ssh_keys_tenant ON ssh_keys(tenant_id, controller_id);",
    )?;
    // default 租户必须存在：旧数据与 Basic 管理员都映射到它
    conn.execute(
        "INSERT OR IGNORE INTO tenants(id, name, status, policy_json, created_at)
         VALUES(?1, 'Default', 'active', '{}', ?2)",
        rusqlite::params![DEFAULT_TENANT, now_epoch() as i64],
    )?;
    Ok(())
}

/// 读取表的列名集合（用于幂等 ALTER）
fn table_columns(conn: &Connection, table: &str) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    if let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})"))
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1))
    {
        set = rows.filter_map(|r| r.ok()).collect();
    }
    set
}

/// 旧库平滑升级：列不存在才 ALTER，重复启动无副作用
fn ensure_column(conn: &Connection, table: &str, col: &str, decl: &str) -> Result<()> {
    if !table_columns(conn, table).contains(col) {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"), [])?;
        info!("迁移：{table} 新增列 {col}");
    }
    Ok(())
}

// ============================================================
// 平台骨架：多租户 / 编队策略 / 会话票据 / API token
// ============================================================
/// 历史数据与 Basic 管理员统一落入的租户
const DEFAULT_TENANT: &str = "default";

/// 会话票据 TTL：一次性、30 秒内必须被消费
const SESSION_TICKET_TTL_SECS: i64 = 30;

/// 已知 scope 集合（不含隐式含义：admin 覆盖其余全部）
const KNOWN_SCOPES: &[&str] = &[
    "devices:read",
    "devices:write",
    "sessions:control",
    "audit:read",
    "admin",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ApiRole {
    Admin,
    Operator,
    Viewer,
}

impl ApiRole {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "admin" => Some(Self::Admin),
            "operator" => Some(Self::Operator),
            "viewer" => Some(Self::Viewer),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Operator => "operator",
            Self::Viewer => "viewer",
        }
    }

    /// 未显式指定 scopes 时按角色取默认集合
    fn default_scopes(self) -> Vec<String> {
        let v: &[&str] = match self {
            Self::Admin => KNOWN_SCOPES,
            Self::Operator => &["devices:read", "devices:write", "sessions:control", "audit:read"],
            Self::Viewer => &["devices:read"],
        };
        v.iter().map(|s| s.to_string()).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthKind {
    Basic,
    Bearer,
}

impl AuthKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Bearer => "bearer",
        }
    }
}

/// 统一鉴权上下文：Basic 管理员与 Bearer token 都收敛成这一份结构。
/// 所有查询必须带 `tenant_id`，scope 判定只看 `scopes`。
#[derive(Debug, Clone)]
struct AuthContext {
    tenant_id: String,
    subject: String,
    role: ApiRole,
    scopes: Vec<String>,
    auth_kind: AuthKind,
}

impl AuthContext {
    /// Basic 管理员：行为与旧版本完全一致，映射到 default 租户 admin
    fn basic_admin(user: &str) -> Self {
        Self {
            tenant_id: DEFAULT_TENANT.to_string(),
            subject: user.to_string(),
            role: ApiRole::Admin,
            scopes: ApiRole::Admin.default_scopes(),
            auth_kind: AuthKind::Basic,
        }
    }

    fn is_admin(&self) -> bool {
        self.scopes.iter().any(|s| s == "admin")
    }

    fn has_scope(&self, scope: &str) -> bool {
        self.is_admin() || self.scopes.iter().any(|s| s == scope)
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "tenant_id": self.tenant_id,
            "subject": self.subject,
            "role": self.role.as_str(),
            "scopes": self.scopes,
            "auth_kind": self.auth_kind.as_str(),
        })
    }
}

fn forbidden(msg: impl Into<String>) -> Response {
    (StatusCode::FORBIDDEN, msg.into()).into_response()
}

/// scope 不足时返回 403；足够时返回 None
fn require_scope(auth: &AuthContext, scope: &str) -> Option<Response> {
    if auth.has_scope(scope) {
        None
    } else {
        Some(forbidden(format!("缺少权限：{scope}")))
    }
}

fn require_admin(auth: &AuthContext) -> Option<Response> {
    if auth.is_admin() {
        None
    } else {
        Some(forbidden("该操作需要 admin 权限"))
    }
}

fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    format!("{:x}", h.finalize())
}

/// 解析 `rbt_<id>_<secret>`；格式不合法直接视为无效凭据
fn parse_api_token(raw: &str) -> Option<(&str, &str)> {
    let rest = raw.strip_prefix("rbt_")?;
    let (id, secret) = rest.split_once('_')?;
    if id.is_empty() || id.len() > 64 || secret.len() < 16 || secret.len() > 256 {
        return None;
    }
    let ok = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric());
    if !ok(id) || !ok(secret) {
        return None;
    }
    Some((id, secret))
}

/// 入库形式：sha256("<id>:<secret>")，库内不保存任何可还原的明文
fn api_token_hash(id: &str, secret: &str) -> String {
    sha256_hex(&format!("{id}:{secret}"))
}

/// 设备所属租户（设备不存在时回落到 default）
fn device_tenant(conn: &Connection, device_id: &str) -> String {
    conn.query_row(
        "SELECT tenant_id FROM devices WHERE id=?1",
        rusqlite::params![device_id],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| DEFAULT_TENANT.to_string())
}

/// 设备是否属于该租户
fn device_in_tenant(conn: &Connection, device_id: &str, tenant_id: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM devices WHERE id=?1 AND tenant_id=?2 LIMIT 1",
        rusqlite::params![device_id, tenant_id],
        |_| Ok::<_, rusqlite::Error>(true),
    )
    .unwrap_or(false)
}

/// JSON 深合并：对象逐键递归，其余类型整体覆盖
fn merge_json(base: &mut serde_json::Value, overlay: &serde_json::Value) {
    use serde_json::Value;
    match (base, overlay) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(k) {
                    Some(existing) => merge_json(existing, v),
                    None => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (b, o) => *b = o.clone(),
    }
}

fn parse_policy_json(raw: &str) -> serde_json::Value {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) if v.is_object() => v,
        _ => serde_json::json!({}),
    }
}

/// 策略继承解析：租户默认 → 编队祖先链（root→leaf）逐层深合并。
/// 设备未分配编队时只返回租户默认策略。
fn resolve_policy(
    conn: &Connection,
    tenant_id: &str,
    fleet_id: Option<i64>,
) -> serde_json::Value {
    let mut out = conn
        .query_row(
            "SELECT policy_json FROM tenants WHERE id=?1",
            rusqlite::params![tenant_id],
            |r| r.get::<_, String>(0),
        )
        .map(|s| parse_policy_json(&s))
        .unwrap_or_else(|_| serde_json::json!({}));

    // 先收集祖先链（带环/深度保护），再自根向下合并
    let mut chain: Vec<i64> = Vec::new();
    let mut cur = fleet_id;
    let mut depth = 0;
    while let Some(id) = cur {
        if depth >= 16 || chain.contains(&id) {
            warn!("编队策略继承链过深或存在环，已截断 id={id}");
            break;
        }
        chain.push(id);
        depth += 1;
        cur = conn
            .query_row(
                "SELECT parent_id FROM fleets WHERE id=?1 AND tenant_id=?2",
                rusqlite::params![id, tenant_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten();
    }
    for id in chain.iter().rev() {
        if let Ok(raw) = conn.query_row(
            "SELECT policy_json FROM fleets WHERE id=?1 AND tenant_id=?2",
            rusqlite::params![id, tenant_id],
            |r| r.get::<_, String>(0),
        ) {
            merge_json(&mut out, &parse_policy_json(&raw));
        }
    }
    out
}

/// 已落库的会话票据（明文不落库，只能由签发方持有）
#[derive(Debug, Clone)]
struct TicketRecord {
    session_id: String,
    tenant_id: String,
    device_id: String,
    subject: String,
    expires_at: i64,
    consumed_at: Option<i64>,
    mode: TicketMode,
}

/// 票据用途：view = 只读查看，record = 只读录制（两者都不允许上行输入）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TicketMode {
    View,
    Record,
}

impl TicketMode {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "view" => Some(Self::View),
            "record" => Some(Self::Record),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Record => "record",
        }
    }
    /// record 端不出图、不做 AIMD，只保留链路心跳；view 端可回填 MediaFeedback
    fn allows_feedback(self) -> bool {
        matches!(self, Self::View)
    }
}

fn issue_session_ticket(
    conn: &Connection,
    session_id: &str,
    tenant_id: &str,
    device_id: &str,
    subject: &str,
    ttl_secs: i64,
    mode: TicketMode,
) -> rusqlite::Result<(String, i64)> {
    let token = random_hex(32);
    let hash = sha256_hex(&token);
    let now = now_epoch() as i64;
    let expires_at = now + ttl_secs.max(1);
    conn.execute(
        "INSERT INTO session_tickets(token_hash, session_id, tenant_id, device_id, subject,
            created_at, expires_at, mode)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        rusqlite::params![
            hash,
            session_id,
            tenant_id,
            device_id,
            subject,
            now,
            expires_at,
            mode.as_str()
        ],
    )?;
    Ok((token, expires_at))
}

/// 只校验不消费：区分 not_found / consumed / expired
fn verify_session_ticket(conn: &Connection, token: &str) -> Result<TicketRecord, &'static str> {
    let hash = sha256_hex(token);
    let rec = conn
        .query_row(
            "SELECT session_id, tenant_id, device_id, subject, expires_at, consumed_at, mode
             FROM session_tickets WHERE token_hash=?1",
            rusqlite::params![hash],
            |r| {
                let mode: String = r.get(6)?;
                Ok(TicketRecord {
                    session_id: r.get(0)?,
                    tenant_id: r.get(1)?,
                    device_id: r.get(2)?,
                    subject: r.get(3)?,
                    expires_at: r.get(4)?,
                    consumed_at: r.get(5)?,
                    mode: TicketMode::parse(&mode).unwrap_or(TicketMode::View),
                })
            },
        )
        .map_err(|_| "not_found")?;
    if rec.consumed_at.is_some() {
        return Err("consumed");
    }
    if rec.expires_at <= now_epoch() as i64 {
        return Err("expired");
    }
    Ok(rec)
}

/// 原子消费（不改调用方的绑定校验）：并发下只有一次 UPDATE 能命中
fn consume_ticket_once(conn: &Connection, token: &str) -> Result<TicketRecord, &'static str> {
    let rec = verify_session_ticket(conn, token)?;
    let now = now_epoch() as i64;
    let n = conn
        .execute(
            "UPDATE session_tickets SET consumed_at=?1
             WHERE token_hash=?2 AND consumed_at IS NULL AND expires_at > ?1",
            rusqlite::params![now, sha256_hex(token)],
        )
        .map_err(|_| "db_error")?;
    if n == 0 {
        return Err("expired");
    }
    Ok(rec)
}

/// Web viewer 建连时消费票据：除一次性/过期外，还要求会话仍 active 且租户、设备对齐
/// （票据里已绑定 tenant/device/subject，这里再与会话行交叉校验，防止会话被改绑）。
fn consume_viewer_ticket(conn: &Connection, token: &str) -> Result<TicketRecord, &'static str> {
    let rec = verify_session_ticket(conn, token)?;
    let (tenant, device, state): (String, String, String) = conn
        .query_row(
            "SELECT tenant_id, device_id, state FROM sessions WHERE id=?1",
            rusqlite::params![&rec.session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| "session_not_found")?;
    if tenant != rec.tenant_id || device != rec.device_id {
        return Err("mismatched");
    }
    if state != "active" {
        return Err("session_ended");
    }
    consume_ticket_once(conn, token)
}

/// 一次性消费：票据必须绑定同一 tenant/session/subject，且未过期、未消费。
#[cfg(test)]
fn consume_session_ticket(
    conn: &Connection,
    token: &str,
    session_id: &str,
    tenant_id: &str,
    subject: &str,
) -> Result<TicketRecord, &'static str> {
    let rec = verify_session_ticket(conn, token)?;
    if rec.session_id != session_id || rec.tenant_id != tenant_id || rec.subject != subject {
        return Err("mismatched");
    }
    consume_ticket_once(conn, token)
}

/// 心跳：只更新内存中的待落库状态，由后台任务批量提交（见 `flush_presence`）。
///
/// 旧实现每次心跳都做一次独立 UPDATE，等于每次心跳一次 fsync；在默认 journal 模式下
/// 单连接写上限约 400 次/秒，15s 心跳下数千台设备就会把全局 DB 锁打满。
fn touch_device(state: &AppState, id: &Option<String>, busy: Option<bool>) {
    let Some(id) = id.as_ref() else { return };
    let mut p = state.rt.presence.lock();
    let e = p.dirty.entry(id.clone()).or_insert(PresenceEntry {
        last_seen: 0,
        busy: None,
    });
    e.last_seen = now_epoch();
    if busy.is_some() {
        e.busy = busy;
    }
}

/// 把内存中的在线状态批量写入 devices 表：单事务、一次提交。
/// 返回实际写入的条数；失败时把本批数据放回待落库队列，避免状态丢失。
async fn flush_presence(state: &AppState) -> usize {
    let batch: Vec<(String, u64, Option<bool>)> = {
        let mut p = state.rt.presence.lock();
        if p.dirty.is_empty() {
            return 0;
        }
        p.dirty.drain().map(|(k, v)| (k, v.last_seen, v.busy)).collect()
    };
    let count = batch.len();
    let retry = batch.clone();
    let res = db_op(state, move |conn| -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        {
            let mut with_busy = tx.prepare("UPDATE devices SET last_seen=?1, busy=?2 WHERE id=?3")?;
            let mut only_seen = tx.prepare("UPDATE devices SET last_seen=?1 WHERE id=?2")?;
            for (id, ts, busy) in &batch {
                match busy {
                    Some(b) => {
                        with_busy.execute(rusqlite::params![ts, *b as i64, id])?;
                    }
                    None => {
                        only_seen.execute(rusqlite::params![ts, id])?;
                    }
                }
            }
        }
        tx.commit()
    })
    .await;
    if let Err(e) = res {
        error!("在线状态批量落库失败（{count} 条，将重试）: {e}");
        let mut p = state.rt.presence.lock();
        for (id, ts, busy) in retry {
            p.dirty
                .entry(id)
                .or_insert(PresenceEntry { last_seen: ts, busy });
        }
        return 0;
    }
    count
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 高频拒绝事件的审计节流窗口
const AUDIT_THROTTLE: Duration = Duration::from_secs(5);

fn audit_gate_allow(state: &AppState, event: &str, actor: &str, peer: &str) -> bool {
    let key = format!("{event}|{actor}|{peer}");
    let now = Instant::now();
    let mut gate = state.rt.audit_gate.lock();
    if gate.len() > 4096 {
        gate.retain(|_, t| now.duration_since(*t) < AUDIT_THROTTLE);
    }
    match gate.get(&key) {
        Some(t) if now.duration_since(*t) < AUDIT_THROTTLE => false,
        _ => {
            gate.insert(key, now);
            true
        }
    }
}

/// 审计日志：关键事件落 SQLite，管理端「审计日志」页可查。
///
/// 写入失败不再被静默吞掉：计入 `audit_failures` 并打 error 日志。`sdp_blocked` /
/// `connect_blocked` 属可被外部高频触发的拒绝事件，按 (event,actor,peer) 做 5s 节流，
/// 避免「用无效 Sdp 刷审计表」的放大攻击。
async fn audit(state: &AppState, event: &str, actor: &str, peer: &str, detail: &str) {
    audit_in(state, None, event, actor, peer, detail).await;
}

/// 带租户的审计写入：HTTP 侧用 `Some(ctx.tenant_id)`；WS 侧传 `None`，
/// 由 SQL 从 devices 表回填（找不到设备时落 default，保持历史行为）。
async fn audit_in(
    state: &AppState,
    tenant: Option<&str>,
    event: &str,
    actor: &str,
    peer: &str,
    detail: &str,
) {
    if matches!(event, "sdp_blocked" | "connect_blocked")
        && !audit_gate_allow(state, event, actor, peer)
    {
        state
            .rt
            .counters
            .audit_throttled
            .fetch_add(1, Ordering::Relaxed);
        return;
    }
    let ts = now_epoch() as i64;
    let (ev, ac, pe, de) = (
        event.to_string(),
        actor.to_string(),
        peer.to_string(),
        detail.to_string(),
    );
    let tenant = tenant.map(|t| t.to_string());
    let res = db_op(state, move |conn| {
        match tenant {
            Some(t) => conn.execute(
                "INSERT INTO audit(ts, event, actor, peer, detail, tenant_id)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                rusqlite::params![ts, ev, ac, pe, de, t],
            ),
            None => conn.execute(
                "INSERT INTO audit(ts, event, actor, peer, detail, tenant_id)
                 VALUES(?1,?2,?3,?4,?5,
                    COALESCE((SELECT tenant_id FROM devices WHERE id=?3),
                             (SELECT tenant_id FROM devices WHERE id=?4),
                             ?6))",
                rusqlite::params![ts, ev, ac, pe, de, DEFAULT_TENANT],
            ),
        }
    })
    .await;
    if let Err(e) = res {
        state
            .rt
            .counters
            .audit_failures
            .fetch_add(1, Ordering::Relaxed);
        error!("审计写入失败 event={event} actor={actor} peer={peer}: {e}");
    }
}

/// 出站队列投递：满/关闭时丢弃并计数，绝不阻塞信令任务。
fn push_msg(state: &AppState, slot: &ClientSlot, msg: WsMsg) -> bool {
    match slot.tx.try_send(msg) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            state
                .rt
                .counters
                .outbound_dropped
                .fetch_add(1, Ordering::Relaxed);
            warn!("出站队列已满，丢弃一条服务端消息（对端消费过慢）");
            false
        }
        Err(TrySendError::Closed(_)) => false,
    }
}

/// 每 IP 每分钟注册次数限速（滑动窗口）
fn register_allowed(state: &AppState, ip: &str) -> bool {
    let limit = state.rt.limits.register_per_min;
    if limit == 0 {
        return true;
    }
    let now = now_epoch();
    let mut map = state.rt.reg_rate.lock();
    if map.len() > 8192 {
        map.retain(|_, (start, _)| now.saturating_sub(*start) < 60);
    }
    let e = map.entry(ip.to_string()).or_insert((now, 0));
    if now.saturating_sub(e.0) >= 60 {
        *e = (now, 0);
    }
    if e.1 >= limit {
        return false;
    }
    e.1 += 1;
    true
}

/// 注册报文的长度/字符集校验：HTTP 侧有 `validate_device_id`，WS 侧此前完全没有，
/// 任意超长 id/pubkey 会被写进 HashMap 与数据库（内存/磁盘放大）。
fn validate_ws_registration(
    id: &str,
    pubkey: &str,
    hostname: Option<&str>,
) -> std::result::Result<(), &'static str> {
    if id.is_empty() || id.len() > 64 {
        return Err("device id length must be 1..=64");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("device id must be ascii alphanumeric/-/_");
    }
    if pubkey.is_empty() || pubkey.len() > 256 {
        return Err("pubkey length must be 1..=256");
    }
    if let Some(h) = hostname {
        if h.len() > 128 {
            return Err("hostname too long");
        }
    }
    Ok(())
}


/// 检查此刻 controller→controlled 是否在有效授权窗口内（精确匹配、一对一）
fn grant_active(conn: &Connection, controller: &str, controlled: &str, now: u64) -> bool {
    let mut stmt = match conn.prepare(
        "SELECT 1 FROM grants WHERE controller_id=?1 AND controlled_id=?2
         AND revoked=0 AND start_at<=?3 AND end_at>?3 LIMIT 1",
    ) {
        Ok(s) => s,
        Err(e) => {
            error!("grant 查询编译失败: {e}");
            return false;
        }
    };
    stmt.exists(rusqlite::params![controller, controlled, now])
        .unwrap_or(false)
}

/// 获取当前生效的某设备的对端列表（限定在租户内）
fn current_peers(conn: &Connection, tenant_id: &str, id: &str, role: Role, now: u64) -> Vec<String> {
    let (self_col, peer_col) = match role {
        Role::Controller => ("controller_id", "controlled_id"),
        Role::Controlled => ("controlled_id", "controller_id"),
    };
    // 通配授权以 '*' 出现在结果里，调用方据 this 判定「任意主控端均可」
    let sql = format!(
        "SELECT {peer_col} FROM grants WHERE {self_col}=?1 AND tenant_id=?3
         AND revoked=0 AND start_at<=?2 AND end_at>?2"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            error!("peers 查询编译失败: {e}");
            return Vec::new();
        }
    };
    let rows = match stmt.query_map(rusqlite::params![id, now, tenant_id], |r| {
        r.get::<_, String>(0)
    }) {
        Ok(r) => r,
        Err(e) => {
            error!("peers 查询失败: {e}");
            return Vec::new();
        }
    };
    rows.filter_map(|r| r.ok()).collect()
}

// ============================================================
// 一键安装 / 公钥下发 辅助
// ============================================================
/// 32 字节随机 hex（安装令牌）
fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// 把 `--public-url` 归一化为 (HTTP 基址, WS 地址)。
/// 接受 http(s):// / ws(s):// / 裸 host 三种写法，尾部 /ws 自动补齐或剥离。
fn normalize_public_url(raw: &str) -> Option<(String, String)> {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() {
        return None;
    }
    let (http, ws) = if let Some(rest) = s.strip_prefix("wss://") {
        (format!("https://{rest}"), format!("wss://{rest}"))
    } else if let Some(rest) = s.strip_prefix("ws://") {
        (format!("http://{rest}"), format!("ws://{rest}"))
    } else if s.starts_with("https://") {
        (s.to_string(), s.replacen("https://", "wss://", 1))
    } else if s.starts_with("http://") {
        (s.to_string(), s.replacen("http://", "ws://", 1))
    } else {
        (format!("http://{s}"), format!("ws://{s}"))
    };
    let http = http.trim_end_matches("/ws").trim_end_matches('/').to_string();
    let ws = ws.trim_end_matches('/').to_string();
    let ws = if ws.ends_with("/ws") {
        ws
    } else {
        format!("{ws}/ws")
    };
    Some((http, ws))
}

/// 对外基址：优先 `--public-url`，否则按反向代理头推导
fn public_bases(state: &AppState, headers: &HeaderMap) -> (String, String) {
    if let Some(v) = normalize_public_url(&state.public_url) {
        return v;
    }
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1:8088")
        .to_string();
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .unwrap_or("http");
    let http = format!("{proto}://{host}");
    let ws = format!(
        "{}://{host}/ws",
        if proto == "https" { "wss" } else { "ws" }
    );
    (http, ws)
}

/// 真实客户端 IP（Caddy 反代时取 X-Forwarded-For 首个）
fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .or_else(|| headers.get("x-real-ip"))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_string())
        .unwrap_or_default()
}

/// 校验 ed25519 分离签名（公钥/签名均为 Base64）
fn verify_ed25519(pubkey_b64: &str, msg: &[u8], sig_b64: &str) -> bool {
    use base64::Engine as _;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    let b64 = base64::engine::general_purpose::STANDARD;
    let (Ok(pk), Ok(sig)) = (b64.decode(pubkey_b64), b64.decode(sig_b64)) else {
        return false;
    };
    let (Ok(pk), Ok(sig)): (Result<[u8; 32], _>, Result<[u8; 64], _>) =
        (pk.try_into(), sig.try_into())
    else {
        return false;
    };
    match VerifyingKey::from_bytes(&pk) {
        Ok(vk) => vk.verify(msg, &Signature::from_bytes(&sig)).is_ok(),
        Err(_) => false,
    }
}

/// OpenSSH 公钥行基本格式校验（单行、已知算法、长度上限）
fn validate_ssh_pubkey(pubkey: &str) -> Result<(), String> {
    let p = pubkey.trim();
    if p.is_empty() || p.len() > 4096 {
        return Err("公钥为空或过长".into());
    }
    if p.contains('\n') || p.contains('\r') {
        return Err("公钥必须为单行".into());
    }
    const ALGS: &[&str] = &[
        "ssh-ed25519 ",
        "ssh-rsa ",
        "ecdsa-sha2-",
        "sk-ssh-ed25519@openssh.com ",
        "sk-ecdsa-sha2-",
    ];
    if !ALGS.iter().any(|a| p.starts_with(a)) {
        return Err("公钥算法不支持（需 ssh-ed25519 / ssh-rsa / ecdsa）".into());
    }
    if p.split_whitespace().count() < 2 {
        return Err("公钥格式不完整".into());
    }
    Ok(())
}

// ============================================================
// WebSocket handler（axum 0.8 原生 WebSocket）
// ============================================================
/// 连接计数守卫：无论正常退出还是 panic 都会归还名额
struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `/ws` 的查询参数：浏览器无法给 WebSocket 设置 Authorization 头，
/// 因此额外支持 `?ticket=<ticket>`（票据 30s 一次性，风险有界；见协议文档）。
#[derive(Debug, Default, Deserialize)]
struct WsQuery {
    #[serde(default)]
    ticket: Option<String>,
}

/// 已通过票据校验、等待升级的 viewer 上下文
#[derive(Debug, Clone)]
struct ViewerCtx {
    id: String,
    session_id: String,
    tenant_id: String,
    device_id: String,
    subject: String,
    mode: TicketMode,
}

async fn ws_upgrade(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<WsQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    // 连接数上限：先占位再判断，避免并发下超卖
    let rt = state.rt.clone();
    let current = rt.active_conns.fetch_add(1, Ordering::AcqRel) + 1;
    if current > rt.limits.max_clients {
        rt.active_conns.fetch_sub(1, Ordering::AcqRel);
        rt.counters.ws_rejected.fetch_add(1, Ordering::Relaxed);
        warn!(
            "拒绝 WS 连接：已达上限 {}（当前 {}）",
            rt.limits.max_clients, current
        );
        return (StatusCode::SERVICE_UNAVAILABLE, "connection limit reached").into_response();
    }
    let guard = ConnGuard(rt.active_conns.clone());

    // Caddy 在前面反代，真实公网 IP 在 X-Forwarded-For 首个地址
    let peer_ip = client_ip(&headers);
    let max_frame = rt.limits.ws_max_frame;

    // 带 Bearer / ?ticket= 的是 Web 只读查看端；旧 Agent/主控端从不带这些，路径不变
    let ticket = bearer_token(&headers)
        .map(|s| s.to_string())
        .or_else(|| q.ticket.clone())
        .filter(|t| !t.trim().is_empty());
    if let Some(ticket) = ticket {
        let ctx = match prepare_viewer(&state, ticket.trim(), &peer_ip).await {
            Ok(c) => c,
            // guard 在此 drop，连接名额归还
            Err((code, msg)) => return (code, msg).into_response(),
        };
        rt.counters.ws_accepted.fetch_add(1, Ordering::Relaxed);
        return upgrade
            .max_message_size(max_frame)
            .max_frame_size(max_frame)
            .on_upgrade(move |socket| async move {
                let _guard = guard;
                if let Err(e) = handle_viewer_socket(socket, state, ctx, peer_ip).await {
                    error!("viewer ws error: {e}");
                }
            });
    }

    rt.counters.ws_accepted.fetch_add(1, Ordering::Relaxed);
    upgrade
        .max_message_size(max_frame)
        .max_frame_size(max_frame)
        .on_upgrade(move |socket| async move {
            let _guard = guard;
            if let Err(e) = handle_socket(socket, state, peer_ip).await {
                error!("ws error: {e}");
            }
        })
}

/// 票据 → viewer 上下文。顺序刻意做成「先校验、再判在线、最后消费」：
/// 设备离线时不消费票据，客户端可在 30s TTL 内重试。
async fn prepare_viewer(
    state: &AppState,
    ticket: &str,
    peer_ip: &str,
) -> Result<ViewerCtx, (StatusCode, String)> {
    let tk = ticket.to_string();
    let rec = db_op(state, move |conn| verify_session_ticket(conn, &tk)).await;
    let rec = match rec {
        Ok(r) => r,
        Err(reason) => {
            state
                .rt
                .counters
                .viewer_ticket_rejected
                .fetch_add(1, Ordering::Relaxed);
            warn!("viewer 票据被拒绝：{reason} ip={peer_ip}");
            return Err((StatusCode::UNAUTHORIZED, "invalid ticket".into()));
        }
    };
    if !state.clients.read().contains_key(&rec.device_id) {
        state
            .rt
            .counters
            .viewer_ticket_rejected
            .fetch_add(1, Ordering::Relaxed);
        warn!(
            "viewer 连接被拒绝：被控端 {} 不在线（session={}）",
            rec.device_id, rec.session_id
        );
        return Err((StatusCode::CONFLICT, "agent offline".into()));
    }
    let tk2 = ticket.to_string();
    let consumed = db_op(state, move |conn| consume_viewer_ticket(conn, &tk2)).await;
    let rec = match consumed {
        Ok(r) => r,
        Err(reason) => {
            state
                .rt
                .counters
                .viewer_ticket_rejected
                .fetch_add(1, Ordering::Relaxed);
            warn!("viewer 票据消费失败：{reason} session={}", rec.session_id);
            return Err((StatusCode::UNAUTHORIZED, "invalid ticket".into()));
        }
    };
    let viewer_id = format!("v{}", random_hex(6));
    audit_in(
        state,
        Some(&rec.tenant_id),
        "viewer_join",
        &rec.subject,
        &rec.device_id,
        &format!(
            "session={} mode={} viewer={viewer_id} ip={peer_ip}",
            rec.session_id,
            rec.mode.as_str()
        ),
    )
    .await;
    Ok(ViewerCtx {
        id: viewer_id,
        session_id: rec.session_id,
        tenant_id: rec.tenant_id,
        device_id: rec.device_id,
        subject: rec.subject,
        mode: rec.mode,
    })
}

/// viewer 只读会话：只下行媒体/控制，上行仅白名单 ctrl 消息
async fn handle_viewer_socket(
    mut socket: axum::extract::ws::WebSocket,
    state: AppState,
    ctx: ViewerCtx,
    _peer_ip: String,
) -> Result<()> {
    use axum::extract::ws::Message as WsFrame;

    // 媒体帧比信令大且密，出站队列给 4 倍余量；满则丢帧，绝不阻塞其他连接
    let (tx, mut rx) = mpsc::channel::<DownFrame>(state.rt.limits.ws_queue.max(1) * 4);
    let slot = Arc::new(ViewerSlot {
        id: ctx.id.clone(),
        tx: tx.clone(),
    });
    state
        .viewers
        .write()
        .entry(ctx.device_id.clone())
        .or_default()
        .insert(ctx.id.clone(), slot.clone());
    state
        .rt
        .counters
        .viewer_joined
        .fetch_add(1, Ordering::Relaxed);

    // 告知 Agent：只读查看端加入（Incoming.viewer=true，旧 Agent 忽略该字段）
    let agent = state.clients.read().get(&ctx.device_id).cloned();
    let agent_online = agent
        .as_ref()
        .map(|a| {
            push_msg(
                &state,
                a,
                WsMsg::Incoming {
                    from: ctx.id.clone(),
                    peer_pubkey: String::new(),
                    viewer: true,
                },
            )
        })
        .unwrap_or(false);

    // 握手回执：页面据此显示「已连接，等待首帧」
    let ack = serde_json::json!({
        "type": "viewer_joined",
        "viewer": ctx.id,
        "session_id": ctx.session_id,
        "device_id": ctx.device_id,
        "mode": ctx.mode.as_str(),
        "agent_online": agent_online,
    })
    .to_string();
    let _ = tx.try_send(DownFrame::Json(ack));

    loop {
        tokio::select! {
            frame = socket.recv() => {
                let frame = match frame {
                    Some(Ok(f)) => f,
                    None | Some(Err(_)) => break,
                };
                match frame {
                    WsFrame::Text(t) => handle_viewer_text(&state, &ctx, t.as_str()).await,
                    // 上行媒体（浏览器 WebCodecs 只解码不编码）一律拒绝
                    WsFrame::Binary(_) => {
                        state
                            .rt
                            .counters
                            .viewer_messages_blocked
                            .fetch_add(1, Ordering::Relaxed);
                        warn!("viewer {} 上行二进制帧被拒绝", ctx.id);
                    }
                    WsFrame::Close(_) => break,
                    _ => {}
                }
            }
            out = rx.recv() => {
                let Some(out) = out else { break };
                let frame = match out {
                    DownFrame::Json(s) => WsFrame::Text(s.into()),
                    DownFrame::Media(b) => WsFrame::Binary(b.into()),
                };
                if socket.send(frame).await.is_err() {
                    break;
                }
            }
        }
    }

    // 注销 + 通知 Agent，避免被控端一直按「有人看」编码
    {
        let mut map = state.viewers.write();
        let empty = match map.get_mut(&ctx.device_id) {
            Some(m) => {
                m.remove(&ctx.id);
                m.is_empty()
            }
            None => false,
        };
        if empty {
            map.remove(&ctx.device_id);
        }
    }
    if let Some(a) = agent {
        push_msg(
            &state,
            &a,
            WsMsg::ViewerLeft {
                viewer: ctx.id.clone(),
                reason: "closed".into(),
            },
        );
    }
    audit_in(
        &state,
        Some(&ctx.tenant_id),
        "viewer_leave",
        &ctx.subject,
        &ctx.device_id,
        &format!("session={} viewer={}", ctx.session_id, ctx.id),
    )
    .await;
    info!("viewer {} 断开（session={}）", ctx.id, ctx.session_id);
    Ok(())
}

/// 转发层白名单：viewer 只能发链路级 ctrl 消息，input/control 一律拒绝
fn viewer_msg_allowed(mode: TicketMode, tag: &str) -> bool {
    match tag {
        "hello" | "ping" | "request_keyframe" => true,
        // 录制端不解码，不参与 AIMD；回填 feedback 会造成拥塞判断失真
        "media_feedback" => mode.allows_feedback(),
        _ => false,
    }
}

/// Agent → viewer 的控制消息白名单（viewer 只收视频/音频与必要 ctrl 心跳）
const AGENT_TO_VIEWER_ALLOWED: &[&str] = &[
    "stats",
    "pong",
    "hello",
    "monitors",
    "log",
    "driver_status",
];

fn agent_payload_allowed(payload: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return false;
    };
    if let Some(t) = v.get("t").and_then(|x| x.as_str()) {
        return AGENT_TO_VIEWER_ALLOWED.contains(&t);
    }
    // 页面初始化用的媒体参数（采样率/声道/编码器），非 ControlMsg
    matches!(v.get("type").and_then(|x| x.as_str()), Some("media_config"))
}

async fn handle_viewer_text(state: &AppState, ctx: &ViewerCtx, text: &str) {
    let tag = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("t").and_then(|x| x.as_str()).map(|s| s.to_string()));
    let Some(tag) = tag else {
        state
            .rt
            .counters
            .viewer_messages_blocked
            .fetch_add(1, Ordering::Relaxed);
        warn!("viewer {} 消息缺少 t 字段，已拒绝", ctx.id);
        return;
    };
    if !viewer_msg_allowed(ctx.mode, &tag) {
        state
            .rt
            .counters
            .viewer_messages_blocked
            .fetch_add(1, Ordering::Relaxed);
        warn!("viewer {} 越权消息已拒绝：t={tag}", ctx.id);
        return;
    }
    if let Some(agent) = state.clients.read().get(&ctx.device_id).cloned() {
        push_msg(
            state,
            &agent,
            WsMsg::ViewerControl {
                viewer: ctx.id.clone(),
                session_id: ctx.session_id.clone(),
                payload: text.to_string(),
            },
        );
    }
}

/// RBF1 媒体帧最小长度：magic(4)+kind(1)+flags(1)+seq(4)+ts(8)+w(2)+h(2)
const MEDIA_HEADER_LEN: usize = 22;

/// 被控端 → 服务端 → 所有 viewer 的媒体扇出（服务端不解析 H.264，只按设备路由）
fn forward_media(state: &AppState, device_id: &str, bytes: Vec<u8>) {
    if bytes.len() < MEDIA_HEADER_LEN || bytes[4] > 1 {
        warn!("媒体帧格式非法（设备 {device_id}，{} 字节），已丢弃", bytes.len());
        return;
    }
    let viewers = state.viewers.read();
    let Some(map) = viewers.get(device_id) else {
        return;
    };
    let mut sent = 0u64;
    for slot in map.values() {
        if slot.push(state, DownFrame::Media(bytes.clone())) {
            sent += 1;
        }
    }
    if sent > 0 {
        state
            .rt
            .counters
            .media_frames_forwarded
            .fetch_add(sent, Ordering::Relaxed);
    }
}

async fn handle_socket(
    mut socket: axum::extract::ws::WebSocket,
    state: AppState,
    peer_ip: String,
) -> Result<()> {
    use axum::extract::ws::Message as WsFrame;

    // 有界出站队列：对端消费过慢时丢弃并计数，而不是让内存无界增长
    let (tx_back, mut rx_back) = mpsc::channel::<WsMsg>(state.rt.limits.ws_queue.max(1));
    let device_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let device_id_clone = device_id.clone();
    let clients = state.clients.clone();

    loop {
        tokio::select! {
            // —— 收客户端消息 ——
            frame = socket.recv() => {
                let frame = match frame {
                    Some(Ok(f)) => f,
                    None | Some(Err(_)) => break,
                };
                let bytes = match frame {
                    WsFrame::Binary(b) => b.to_vec(),
                    WsFrame::Text(t) => t.as_bytes().to_vec(),
                    _ => continue,
                };
                // 媒体帧（magic "RBF1"）走独立扇出路径，不参与信令 JSON 解析。
                // 未注册的连接没有设备 ID，直接丢弃。
                if bytes.len() >= 4 && bytes.starts_with(b"RBF1") {
                    match device_id.lock().clone() {
                        Some(id) => forward_media(&state, &id, bytes),
                        None => warn!("未注册连接发送媒体帧，已丢弃"),
                    }
                    continue;
                }
                let msg: WsMsg = match serde_json::from_slice(&bytes) {
                    Ok(m) => m,
                    Err(_) => {
                        let _ = tx_back.try_send(WsMsg::Error {
                            code: "bad_json".into(),
                            message: "expected WsMsg JSON".into(),
                        });
                        continue;
                    }
                };
                handle_incoming_msg(msg, &tx_back, &device_id_clone, &clients, &state, &peer_ip).await;
            }
            // —— 服务器→客户端消息转发 ——
            msg = rx_back.recv() => {
                let Some(msg) = msg else { break };
                // 注意：未注册的连接也必须能把 Error 发回去（旧实现在这里直接 continue，
                // 导致 not_registered / invalid_registration 之类的错误对端永远收不到）。
                let bytes = match serde_json::to_vec(&msg) {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                if socket.send(WsFrame::Binary(bytes.into())).await.is_err() {
                    let id = device_id.lock().clone().unwrap_or_default();
                    info!("{id} ws send failed, closing");
                    break;
                }
            }
        }
    }

    // 断线清理：仅当槽位仍属于本连接时移除（防止重连顶替后被旧连接误清）
    if let Some(id) = device_id_clone.lock().clone() {
        let mine = clients
            .read()
            .get(&id)
            .map(|s| s.tx.same_channel(&tx_back))
            .unwrap_or(false);
        if mine {
            clients.write().remove(&id);
            // 掉线即视为空闲：写内存状态，由后台任务批量落库
            touch_device(&state, &Some(id.clone()), Some(false));
            info!("disconnected {id}");
        }
    }
    Ok(())
}


/// 处理客户端发来的 WsMsg（抽成独立 async fn 让 select! 里的代码不膨胀）
async fn handle_incoming_msg(
    msg: WsMsg,
    tx_back: &mpsc::Sender<WsMsg>,
    device_id: &Arc<Mutex<Option<String>>>,
    clients: &Arc<ClientMap>,
    state: &AppState,
    peer_ip: &str,
) {
    match msg {
        WsMsg::Register {
            id,
            role,
            pubkey,
            hostname,
            info,
        } => {
            if let Err(e) = validate_ws_registration(&id, &pubkey, hostname.as_deref()) {
                warn!("REGISTER REJECTED id={id}: {e}");
                let _ = tx_back.try_send(WsMsg::Error {
                    code: "invalid_registration".into(),
                    message: e.into(),
                });
                return;
            }
            // 每 IP 注册限速：只在有 IP 标识（反代透传）时生效
            if !peer_ip.is_empty() && !register_allowed(state, peer_ip) {
                state
                    .rt
                    .counters
                    .register_rate_limited
                    .fetch_add(1, Ordering::Relaxed);
                warn!("REGISTER RATE LIMITED ip={peer_ip} id={id}");
                let _ = tx_back.try_send(WsMsg::Error {
                    code: "rate_limited".into(),
                    message: "too many registrations from this address".into(),
                });
                return;
            }
            info!("REGISTER id={id} role={role}");
            // TOFU 服务端侧：同 id 已在线且公钥不同 → 拒绝抢占会话槽。
            // 注意：这里必须先把结论算出来再释放读锁，parking_lot 的 guard 不能跨 await。
            let conflict = clients
                .read()
                .get(&id)
                .map(|s| s.pubkey != pubkey)
                .unwrap_or(false);
            if conflict {
                warn!("REGISTER REJECTED id={id}: 与在线设备公钥不一致");
                audit(
                    state,
                    "register_conflict",
                    &id,
                    "",
                    "pubkey mismatch with online device",
                )
                .await;
                let _ = tx_back.try_send(WsMsg::Error {
                    code: "id_conflict".into(),
                    message: "device id is online with a different key".into(),
                });
                return;
            }
            let now = now_epoch();
            let d = info.unwrap_or_default();
            let hostname = hostname.or(d.hostname);
            // Agent 自己拿到的公网 IP 更准（Caddy 透传失败时兜底）
            let ip = d
                .ip
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| peer_ip.to_string());
            let (db_id, db_pubkey, db_hostname, db_role) = (
                id.clone(),
                pubkey.clone(),
                hostname.clone(),
                role.to_string(),
            );
            db_op(state, move |conn| {
                conn.execute(
                    "INSERT INTO devices(id, role, pubkey, hostname, model, os, cpu, memory_mb,
                        storage_gb, ip, region, busy, created_at, last_seen)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0,?12,?12)
                     ON CONFLICT(id) DO UPDATE SET role=excluded.role, pubkey=excluded.pubkey,
                     hostname=excluded.hostname, model=excluded.model, os=excluded.os,
                     cpu=excluded.cpu, memory_mb=excluded.memory_mb, storage_gb=excluded.storage_gb,
                     ip=excluded.ip, region=excluded.region, last_seen=excluded.last_seen",
                    rusqlite::params![
                        db_id,
                        db_role,
                        db_pubkey,
                        db_hostname,
                        d.model,
                        d.os,
                        d.cpu,
                        d.memory_mb,
                        d.storage_gb,
                        ip,
                        d.region,
                        now
                    ],
                )
            })
            .await
            .unwrap_or_else(|e| {
                state.rt.counters.db_errors.fetch_add(1, Ordering::Relaxed);
                error!("设备注册写库失败 id={id}: {e}");
                0
            });
            *device_id.lock() = Some(id.clone());
            clients.write().insert(
                id.clone(),
                Arc::new(ClientSlot {
                    tx: tx_back.clone(),
                    role,
                    pubkey,
                    connected_at: now,
                }),
            );
            audit(state, "register", &id, "", &format!("role={role}")).await;
            // 注意：TURN 凭据不在这里发。注册不代表允许开会话，提前发等于把中继带宽
            // 开放给任何能注册的客户端（绕过 grant 授权窗）。改为 Connect 校验通过后签发。
        }

        WsMsg::Connect { target } => {
            let from = match device_id.lock().clone() {
                Some(i) => i,
                None => {
                    let _ = tx_back.try_send(WsMsg::Error {
                        code: "not_registered".into(),
                        message: "call register first".into(),
                    });
                    return;
                }
            };
            let now = now_epoch();
            let from_c = from.clone();
            let target_c = target.clone();
            let allowed = db_op(state, move |conn| {
                grant_active(conn, &from_c, &target_c, now)
            })
            .await;
            if !allowed {
                info!("CONNECT BLOCKED {from}→{target} (no active grant)");
                audit(state, "connect_blocked", &from, &target, "no active grant").await;
                let _ = tx_back.try_send(WsMsg::Error {
                    code: "window_expired".into(),
                    message: "no active authorization window".into(),
                });
                return;
            }
            // 一次读锁内同时取被控端槽位和主控端公钥（下发给被控端的必须是对端主控端的公钥，
            // 否则被控端 TOFU 会固定成自己的公钥，后续 SDP 验签必然失败）
            let (slot, from_pubkey) = {
                let map = clients.read();
                let slot = match map.get(&target).cloned() {
                    Some(s) => s,
                    None => {
                        let _ = tx_back.try_send(WsMsg::Error {
                            code: "target_offline".into(),
                            message: format!("{target} is not online"),
                        });
                        return;
                    }
                };
                let from_pubkey = map.get(&from).map(|s| s.pubkey.clone()).unwrap_or_default();
                (slot, from_pubkey)
            };
            push_msg(
                state,
                &slot,
                WsMsg::Incoming {
                    from: from.clone(),
                    peer_pubkey: from_pubkey,
                    viewer: false,
                },
            );
            let _ = tx_back.try_send(WsMsg::Incoming {
                from: target.clone(),
                peer_pubkey: slot.pubkey.clone(),
                viewer: false,
            });
            // 授权窗校验已通过，此刻才为本会话签发 TURN 临时凭据（两端都要，谁打洞失败谁用）
            if let Some(creds) = state.turn_credentials() {
                let _ = tx_back.try_send(creds.clone());
                push_msg(state, &slot, creds);
            }
            // 会话登记：租户取自被控端设备，策略快照按「租户默认 → 编队链」解析。
            // 仅记录，不改变旧客户端的建连语义。
            let dev_c = target.clone();
            let ctrl_c = from.clone();
            let session_id = db_op(state, move |conn| {
                let tenant = device_tenant(conn, &dev_c);
                let fleet: Option<i64> = conn
                    .query_row(
                        "SELECT fleet_id FROM devices WHERE id=?1",
                        rusqlite::params![&dev_c],
                        |r| r.get(0),
                    )
                    .ok()
                    .flatten();
                let snapshot = resolve_policy(conn, &tenant, fleet).to_string();
                let sid = format!("s{}", random_hex(12));
                let _ = conn.execute(
                    "INSERT INTO sessions(id, tenant_id, device_id, controller_id, kind, state,
                        policy_snapshot, created_at)
                     VALUES(?1,?2,?3,?4,'webrtc','active',?5,?6)",
                    rusqlite::params![&sid, &tenant, &dev_c, &ctrl_c, snapshot, now as i64],
                );
                sid
            })
            .await;
            audit(state, "session_open", &from, &target, &format!("session={session_id}")).await;
            audit(state, "connect", &from, &target, "incoming dispatched").await;
        }

        WsMsg::Sdp {
            to,
            data,
            kind,
            sig,
        } => {
            let from = device_id.lock().clone().unwrap_or_default();
            let peer_role = clients.read().get(&to).map(|s| s.role);
            let now = now_epoch();
            let (from_c, to_c) = (from.clone(), to.clone());
            let active = match peer_role {
                Some(Role::Controlled) => {
                    db_op(state, move |conn| grant_active(conn, &from_c, &to_c, now)).await
                }
                Some(Role::Controller) => {
                    db_op(state, move |conn| grant_active(conn, &to_c, &from_c, now)).await
                }
                _ => false,
            };
            if !active {
                info!("SDP BLOCKED {from}→{to} (window gone)");
                audit(state, "sdp_blocked", &from, &to, "window gone").await;
                let _ = tx_back.try_send(WsMsg::Evict {
                    peer: to.clone(),
                    reason: "window_expired".into(),
                });
                if let Some(slot) = clients.read().get(&to).cloned() {
                    push_msg(
                        state,
                        &slot,
                        WsMsg::Evict {
                            peer: from,
                            reason: "window_expired".into(),
                        },
                    );
                }
                return;
            }
            if let Some(slot) = clients.read().get(&to).cloned() {
                push_msg(
                    state,
                    &slot,
                    WsMsg::Sdp {
                        to: from,
                        data,
                        kind,
                        sig,
                    },
                );
            }
        }

        WsMsg::Ice { to, candidates } => {
            let from = device_id.lock().clone().unwrap_or_default();
            let now = now_epoch();
            let (from_c, to_c) = (from.clone(), to.clone());
            let active = db_op(state, move |conn| {
                grant_active(conn, &from_c, &to_c, now) || grant_active(conn, &to_c, &from_c, now)
            })
            .await;
            if !active {
                return;
            }
            if let Some(slot) = clients.read().get(&to).cloned() {
                push_msg(
                    state,
                    &slot,
                    WsMsg::Ice {
                        to: from,
                        candidates,
                    },
                );
            }
        }

        WsMsg::Keepalive => {
            touch_device(state, &device_id.lock().clone(), None);
        }
        WsMsg::Heartbeat { busy } => {
            touch_device(state, &device_id.lock().clone(), Some(busy));
        }
        WsMsg::SessionEnd { peer, reason } => {
            let me = device_id.lock().clone().unwrap_or_default();
            // 收紧：只允许在双方之间存在有效授权时转发会话结束，否则任意注册者都能
            // 用伪造的 SessionEnd 打断他人会话。
            let now = now_epoch();
            let (a, b) = (me.clone(), peer.clone());
            let allowed = db_op(state, move |conn| {
                grant_active(conn, &a, &b, now) || grant_active(conn, &b, &a, now)
            })
            .await;
            if !allowed {
                state
                    .rt
                    .counters
                    .session_end_blocked
                    .fetch_add(1, Ordering::Relaxed);
                warn!("SESSION_END BLOCKED {me}→{peer}: 无有效授权");
                return;
            }
            audit(state, "session_end", &me, &peer, &reason).await;
            // 会话表同步收尾：任一端发出 SessionEnd 即结束该对设备的活跃会话
            let (a2, b2) = (me.clone(), peer.clone());
            db_op(state, move |conn| {
                conn.execute(
                    "UPDATE sessions SET state='ended', ended_at=?1
                     WHERE state='active'
                       AND ((device_id=?2 AND controller_id=?3)
                         OR (device_id=?3 AND controller_id=?2))",
                    rusqlite::params![now as i64, a2, b2],
                )
                .ok()
            })
            .await;
            if let Some(slot) = clients.read().get(&peer).cloned() {
                push_msg(state, &slot, WsMsg::SessionEnd { peer: me, reason });
            }
        }
        WsMsg::Evict { .. } | WsMsg::Error { .. } => {}
        // 被控端 → server：把控制/统计消息转发给（指定或全部）viewer。
        // 服务端只做白名单过滤与扇出，不解析媒体内容。
        WsMsg::ViewerPayload { viewer, payload } => {
            let Some(me) = device_id.lock().clone() else {
                return;
            };
            if payload.len() > 64 * 1024 || !agent_payload_allowed(&payload) {
                warn!("被控端 {me} 的 viewer 下行消息被拒（超长或不在白名单）");
                return;
            }
            let viewers = state.viewers.read();
            let Some(map) = viewers.get(&me) else { return };
            for slot in map.values() {
                if viewer.is_empty() || slot.id == viewer {
                    slot.push(state, DownFrame::Json(payload.clone()));
                }
            }
        }
        // 服务端 → 被控端：viewer 已离开。Agent 可据此停编码或释放资源，
        // 旧 Agent 反序列化失败会忽略，不影响既有链路。
        WsMsg::ViewerLeft { .. } => {}
        other => {
            warn!("unhandled ws msg: {other:?}");
        }
    }
}


// ============================================================
// HTTP API（管理端用）
// ============================================================
#[derive(Deserialize)]
struct GrantCreate {
    controller_id: String,
    controlled_id: String,
    start_at: Option<i64>,
    /// 时长单位：h（小时）/ d（天）/ m（30 天，月）/ nm（n 个 30 天）
    /// 和 duration_value 配合使用；不传则回退到旧字段 duration_secs
    duration_unit: Option<String>,
    duration_value: Option<u64>,
    #[serde(default)]
    duration_secs: Option<u64>,
    note: Option<String>,
}

fn bad(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, msg.into()).into_response()
}

fn ok_json(v: serde_json::Value) -> Response {
    Json(v).into_response()
}

/// 校验设备 ID：必须是非空纯数字串（与被控端 Agent 生成的 9 位数字一致）
fn validate_device_id(id: &str, field: &str) -> Result<(), String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} 不能为空"));
    }
    if !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "{field} 必须是纯数字（{} 不是合法设备 ID）",
            trimmed
        ));
    }
    Ok(())
}

/// 授权时长上限：400 天。用于挡住 `duration_value` 的极端取值（原实现直接
/// `v as i64 * 2592000`，超大输入会溢出，debug 构建直接 panic）。
const MAX_GRANT_SECS: u64 = 400 * 86_400;

fn compute_duration_secs(g: &GrantCreate) -> Result<i64, String> {
    // 新格式：duration_unit + duration_value
    if let (Some(unit), Some(val)) = (&g.duration_unit, g.duration_value) {
        let per: u64 = match unit.as_str() {
            "h" => 3_600,
            "d" => 86_400,
            "m" | "nm" => 2_592_000, // 30 天；"nm" 为 n × 30 天，合并处理
            other => return Err(format!("未知时长单位 {other}，支持 h/d/m/nm")),
        };
        let secs = val
            .max(1)
            .checked_mul(per)
            .filter(|s| *s <= MAX_GRANT_SECS)
            .ok_or_else(|| format!("时长超出上限（最多 {} 天）", MAX_GRANT_SECS / 86_400))?;
        Ok(secs as i64)
    } else if let Some(s) = g.duration_secs {
        // 旧格式兼容
        Ok(s.max(60).min(MAX_GRANT_SECS) as i64)
    } else {
        Err("必须提供 duration_secs 或 (duration_unit + duration_value)".into())
    }
}

async fn api_grants_create(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(g): Json<GrantCreate>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:write") {
        return r;
    }
    if let Err(e) = validate_device_id(&g.controller_id, "主控端 ID") {
        return bad(e);
    }
    if let Err(e) = validate_device_id(&g.controlled_id, "被控端 ID") {
        return bad(e);
    }
    if g.controller_id == g.controlled_id {
        return bad("主控端和被控端 ID 不能相同");
    }
    let secs = match compute_duration_secs(&g) {
        Ok(s) => s,
        Err(e) => return bad(e),
    };
    let now = now_epoch() as i64;
    let start = g.start_at.unwrap_or(now);
    if start < now - 60 {
        return bad("start_at 不能早于当前时间");
    }
    let end = match start.checked_add(secs) {
        Some(e) => e,
        None => return bad("授权结束时间溢出"),
    };
    let (cid, tid, note) = (g.controller_id.clone(), g.controlled_id.clone(), g.note.clone());
    let tenant = auth.tenant_id.clone();
    // 被控端设备 ID 必须在库中存在（防止给不存在的设备开授权）
    let created: std::result::Result<i64, String> = db_op(&state, move |conn| {
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM devices
                 WHERE id=?1 AND role='controlled' AND tenant_id=?2 LIMIT 1",
                rusqlite::params![&tid, &tenant],
                |_| Ok::<_, rusqlite::Error>(true),
            )
            .unwrap_or(false);
        if !exists {
            return Err(format!("被控端 {tid} 不存在于当前租户的设备列表"));
        }
        conn.execute(
            "INSERT INTO grants(controller_id, controlled_id, start_at, end_at, note, created_at, tenant_id)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            rusqlite::params![&cid, &tid, start, end, &note, now, &tenant],
        )
        .map(|_| conn.last_insert_rowid())
        .map_err(|e| e.to_string())
    })
    .await;
    let id = match created {
        Ok(id) => id,
        Err(e) => return bad(e),
    };
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "grant_create",
        &g.controller_id,
        &g.controlled_id,
        &format!("grant #{id} window [{start},{end})"),
    )
    .await;
    ok_json(serde_json::json!({
        "ok": true,
        "id": id,
        "controller_id": g.controller_id,
        "controlled_id": g.controlled_id,
        "start_at": start,
        "end_at": end,
        "duration_secs": secs,
    }))
}

async fn api_grants_revoke(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:write") {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    // 查出 controller/controlled 以便主动驱逐
    let pair: Option<(String, String)> = db_op(&state, move |conn| {
        let _ = conn.execute(
            "UPDATE grants SET revoked=1 WHERE id=?1 AND tenant_id=?2",
            rusqlite::params![id, &tenant],
        );
        conn.query_row(
            "SELECT controller_id, controlled_id FROM grants WHERE id=?1 AND tenant_id=?2",
            rusqlite::params![id, &tenant],
            |r| Ok::<_, rusqlite::Error>((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .ok()
    })
    .await;
    if let Some((cid, tid)) = &pair {
        audit_in(
            &state,
            Some(&auth.tenant_id),
            "grant_revoke",
            cid,
            tid,
            &format!("grant #{id}"),
        )
        .await;
        let clients = state.clients.read();
        if let Some(s) = clients.get(cid) {
            push_msg(
                &state,
                s,
                WsMsg::Evict {
                    peer: tid.clone(),
                    reason: "revoked".into(),
                },
            );
        }
        if let Some(s) = clients.get(tid) {
            push_msg(
                &state,
                s,
                WsMsg::Evict {
                    peer: cid.clone(),
                    reason: "revoked".into(),
                },
            );
        }
    }
    ok_json(serde_json::json!({"ok": true}))
}

#[derive(Deserialize)]
struct PolicyQuery {
    device: String,
    role: String,
}

async fn api_policy(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(q): Query<PolicyQuery>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:read") {
        return r;
    }
    let role = match Role::from_str_lossy(&q.role) {
        Some(r) => r,
        None => return (StatusCode::BAD_REQUEST, "bad role").into_response(),
    };
    let now = now_epoch();
    let dev = q.device.clone();
    let tenant = auth.tenant_id.clone();
    let peers =
        db_op(&state, move |conn| current_peers(conn, &tenant, &dev, role, now)).await;
    ok_json(serde_json::json!({
        "ok": true,
        "data": {
            "device": q.device,
            "role": role.to_string(),
            "server_time": now,
            "allow_target_ids": peers,
            "poll_seconds": 1,
        }
    }))
}

/// 存活 + 就绪检查：确认数据库可用（SQLite 打不开/损坏时返回 503，
/// 便于反代/监控真正区分「进程活着」与「服务可用」）
async fn health(State(state): State<AppState>) -> Response {
    let db_ok = db_op(&state, |conn| {
        conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0)).is_ok()
    })
    .await;
    if db_ok {
        (StatusCode::OK, "ok").into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "db_unavailable".to_string(),
        )
            .into_response()
    }
}

/// 运行状态与计数器（管理端鉴权）：把「信令延迟/丢弃/审计失败」变成可观测指标
async fn api_status(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let db_ok = db_op(&state, |conn| {
        conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0)).is_ok()
    })
    .await;
    let (online, oldest) = {
        let clients = state.clients.read();
        let oldest = clients.values().map(|s| s.connected_at).min().unwrap_or(0);
        (clients.len(), oldest)
    };
    let c = &state.rt.counters;
    let n = |v: &AtomicU64| v.load(Ordering::Relaxed);
    ok_json(serde_json::json!({
        "ok": true,
        "data": {
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_secs": now_epoch().saturating_sub(state.rt.started_at),
            "db_ok": db_ok,
            "online_clients": online,
            "oldest_connection_secs": if oldest == 0 { 0 } else { now_epoch().saturating_sub(oldest) },
            "pending_presence_writes": state.rt.presence.lock().dirty.len(),
            "active_connections": state.rt.active_conns.load(Ordering::Relaxed),
            "max_clients": state.rt.limits.max_clients,
            // 当前调用方的鉴权上下文（租户 / 角色 / scopes / 凭据类型）
            "auth": auth.to_json(),
            "counters": {
                "ws_accepted": n(&c.ws_accepted),
                "ws_rejected": n(&c.ws_rejected),
                "register_rate_limited": n(&c.register_rate_limited),
                "outbound_dropped": n(&c.outbound_dropped),
                "audit_failures": n(&c.audit_failures),
                "audit_throttled": n(&c.audit_throttled),
                "session_end_blocked": n(&c.session_end_blocked),
                "db_errors": n(&c.db_errors),
                "ai_audit_accepted": n(&c.ai_audit_accepted),
                "ai_audit_duplicates": n(&c.ai_audit_duplicates),
                "ai_audit_rejected": n(&c.ai_audit_rejected),
                "viewer_ticket_rejected": n(&c.viewer_ticket_rejected),
                "viewer_joined": n(&c.viewer_joined),
                "viewer_messages_blocked": n(&c.viewer_messages_blocked),
                "media_frames_forwarded": n(&c.media_frames_forwarded),
                "media_frames_dropped": n(&c.media_frames_dropped),
            },
        }
    }))
}

// ============================================================
// AI 审计接收端
// ============================================================
const AI_MAX_STREAM_ID: usize = 128;
const AI_MAX_HASH_LEN: usize = 128;
const AI_MAX_KIND: usize = 64;

#[derive(Debug, Deserialize)]
struct AiAuditEvent {
    seq: u64,
    ts: i64,
    #[serde(default)]
    prev_hash: String,
    hash: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    payload: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct AiAuditBatch {
    stream_id: String,
    events: Vec<AiAuditEvent>,
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get("authorization")?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        Some(token.trim())
    } else {
        None
    }
}

/// 定长比较，避免逐字节短路泄露 token 前缀
fn const_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn is_hex_field(s: &str) -> bool {
    !s.is_empty() && s.len() <= AI_MAX_HASH_LEN && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 链首 hash 允许空串或全零（长度不限，只看是否全为 '0'）
fn is_zero_or_empty(s: &str) -> bool {
    s.is_empty() || s.bytes().all(|b| b == b'0')
}

/// POST /api/v1/ai/audit
///
/// 接收 AI 侧按 hash 链组织的事件批次：校验 seq 严格递增、prev_hash 与上一条 hash 相连，
/// 重复 seq 幂等跳过。整批在单事务内落库，任何一条不合法则整批回滚（不做部分接受）。
async fn ai_audit_ingest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AiAuditBatch>,
) -> Response {
    if !state.ai.enabled() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "ai audit endpoint disabled",
        )
            .into_response();
    }
    // token 只做比较，绝不写日志
    let ok = bearer_token(&headers)
        .map(|t| const_eq(t, &state.ai.token))
        .unwrap_or(false);
    if !ok {
        state
            .rt
            .counters
            .ai_audit_rejected
            .fetch_add(1, Ordering::Relaxed);
        return unauthorized("invalid bearer token");
    }

    let sid = req.stream_id.trim().to_string();
    if sid.is_empty()
        || sid.len() > AI_MAX_STREAM_ID
        || !sid.bytes().all(|b| b.is_ascii_graphic())
    {
        state
            .rt
            .counters
            .ai_audit_rejected
            .fetch_add(1, Ordering::Relaxed);
        return bad("stream_id 非法（1..=128 可见 ASCII）");
    }
    if req.events.is_empty() {
        return bad("events 不能为空");
    }
    if req.events.len() > state.ai.max_batch {
        state
            .rt
            .counters
            .ai_audit_rejected
            .fetch_add(1, Ordering::Relaxed);
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("单批事件数 {} 超过上限 {}", req.events.len(), state.ai.max_batch),
        )
            .into_response();
    }
    // 批内校验：字段合法 + seq 严格递增（重复 seq 属于非法批次，重放整批由 DB 层幂等处理）
    let mut prev_seq: Option<u64> = None;
    for ev in &req.events {
        if ev.seq > i64::MAX as u64 {
            return bad(format!("seq {} 超出范围", ev.seq));
        }
        if !is_hex_field(&ev.hash) {
            return bad(format!("seq {} 的 hash 不是合法 hex", ev.seq));
        }
        if !ev.prev_hash.is_empty() && !is_hex_field(&ev.prev_hash) {
            return bad(format!("seq {} 的 prev_hash 不是合法 hex", ev.seq));
        }
        if ev.kind.is_empty() || ev.kind.len() > AI_MAX_KIND {
            return bad(format!("seq {} 的 kind 非法（1..=64）", ev.seq));
        }
        if let Some(p) = prev_seq {
            if ev.seq <= p {
                state
                    .rt
                    .counters
                    .ai_audit_rejected
                    .fetch_add(1, Ordering::Relaxed);
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("seq {} 必须严格大于前一条 {p}", ev.seq),
                )
                    .into_response();
            }
        }
        prev_seq = Some(ev.seq);
    }

    let events = req.events;
    let sid_log = sid.clone();
    let result: std::result::Result<(u64, u64), (StatusCode, String)> =
        db_op(&state, move |conn| {
            let mkerr = |e: rusqlite::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            let tx = conn.transaction().map_err(mkerr)?;
            let (accepted, duplicates) = {
                // 该 stream 当前链尾
                let head: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT seq, hash FROM ai_audit WHERE stream_id=?1 ORDER BY seq DESC LIMIT 1",
                        rusqlite::params![&sid],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                    )
                    .ok();
                let mut last_seq: i64 = head.as_ref().map(|(s, _)| *s).unwrap_or(-1);
                let mut expected_prev: Option<String> = head.map(|(_, h)| h);
                let mut accepted = 0u64;
                let mut duplicates = 0u64;
                let received_at = now_epoch() as i64;
                {
                    let mut exists = tx
                        .prepare("SELECT hash FROM ai_audit WHERE stream_id=?1 AND seq=?2")
                        .map_err(mkerr)?;
                    let mut insert = tx
                        .prepare(
                            "INSERT INTO ai_audit(stream_id, seq, ts, prev_hash, hash, kind,
                                payload_json, received_at)
                             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                        )
                        .map_err(mkerr)?;
                    for ev in &events {
                        let seq = ev.seq as i64;
                        let existing: Option<String> = exists
                            .query_row(rusqlite::params![&sid, seq], |r| r.get(0))
                            .ok();
                        if let Some(stored) = existing {
                            // 幂等：同 seq 必须同 hash，否则视为链被篡改
                            if !stored.eq_ignore_ascii_case(&ev.hash) {
                                return Err((
                                    StatusCode::CONFLICT,
                                    format!("seq {seq} 已存在且 hash 不同"),
                                ));
                            }
                            duplicates += 1;
                            continue;
                        }
                        if seq <= last_seq {
                            return Err((
                                StatusCode::UNPROCESSABLE_ENTITY,
                                format!("seq {seq} 不大于已存的最后一条 {last_seq}"),
                            ));
                        }
                        match &expected_prev {
                            Some(prev) => {
                                if !prev.eq_ignore_ascii_case(&ev.prev_hash) {
                                    return Err((
                                        StatusCode::UNPROCESSABLE_ENTITY,
                                        format!("seq {seq} 的 prev_hash 与上一条 hash 不连续"),
                                    ));
                                }
                            }
                            None => {
                                if !is_zero_or_empty(&ev.prev_hash) {
                                    return Err((
                                        StatusCode::UNPROCESSABLE_ENTITY,
                                        "stream 首条事件的 prev_hash 必须为空或全零".to_string(),
                                    ));
                                }
                            }
                        }
                        let payload =
                            serde_json::to_string(&ev.payload).unwrap_or_else(|_| "null".into());
                        insert
                            .execute(rusqlite::params![
                                &sid,
                                seq,
                                ev.ts,
                                &ev.prev_hash,
                                &ev.hash,
                                &ev.kind,
                                payload,
                                received_at
                            ])
                            .map_err(mkerr)?;
                        accepted += 1;
                        last_seq = seq;
                        expected_prev = Some(ev.hash.clone());
                    }
                }
                (accepted, duplicates)
            };
            tx.commit().map_err(mkerr)?;
            Ok((accepted, duplicates))
        })
        .await;

    match result {
        Ok((accepted, duplicates)) => {
            state
                .rt
                .counters
                .ai_audit_accepted
                .fetch_add(accepted, Ordering::Relaxed);
            state
                .rt
                .counters
                .ai_audit_duplicates
                .fetch_add(duplicates, Ordering::Relaxed);
            info!("AI 审计批次入库 stream={sid_log} accepted={accepted} duplicates={duplicates}");
            ok_json(serde_json::json!({
                "accepted": accepted,
                "duplicates": duplicates,
            }))
        }
        Err((code, msg)) => {
            state
                .rt
                .counters
                .ai_audit_rejected
                .fetch_add(1, Ordering::Relaxed);
            warn!("AI 审计批次拒绝 stream={sid_log} code={code}: {msg}");
            (code, msg).into_response()
        }
    }
}

// ---------- 设备列表（含在线状态） ----------
/// 分页参数：两者都不传时保持旧响应形状（`{"ok":true,"data":[...]}`）
#[derive(Debug, Deserialize)]
struct DeviceQuery {
    limit: Option<u32>,
    offset: Option<u32>,
}

/// 分页默认值与上限（管理端一次最多取 500 台，避免大租户拖垮单次响应）
const DEFAULT_PAGE_LIMIT: u32 = 100;
const MAX_PAGE_LIMIT: u32 = 500;

async fn api_devices(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(q): Query<DeviceQuery>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:read") {
        return r;
    }
    let paged = q.limit.is_some() || q.offset.is_some();
    let limit = q.limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT) as i64;
    let offset = q.offset.unwrap_or(0) as i64;
    let tenant = auth.tenant_id.clone();
    let (mut rows, total): (Vec<serde_json::Value>, i64) = db_op(&state, move |conn| {
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM devices WHERE tenant_id=?1",
                rusqlite::params![&tenant],
                |r| r.get(0),
            )
            .unwrap_or(0);
        // 无参数时用旧 SQL（不分页），保持旧客户端拿全量的行为
        let sql = if paged {
            "SELECT id, role, COALESCE(pubkey,''), COALESCE(hostname,''), created_at, last_seen,
                    COALESCE(model,''), COALESCE(os,''), COALESCE(cpu,''),
                    COALESCE(memory_mb,0), COALESCE(storage_gb,0), COALESCE(ip,''),
                    COALESCE(region,''), COALESCE(busy,0), fleet_id, tenant_id
             FROM devices WHERE tenant_id=?1 ORDER BY last_seen DESC LIMIT ?2 OFFSET ?3"
        } else {
            "SELECT id, role, COALESCE(pubkey,''), COALESCE(hostname,''), created_at, last_seen,
                    COALESCE(model,''), COALESCE(os,''), COALESCE(cpu,''),
                    COALESCE(memory_mb,0), COALESCE(storage_gb,0), COALESCE(ip,''),
                    COALESCE(region,''), COALESCE(busy,0), fleet_id, tenant_id
             FROM devices WHERE tenant_id=?1 ORDER BY last_seen DESC"
        };
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "role": r.get::<_, String>(1)?,
                "pubkey": r.get::<_, String>(2)?,
                "hostname": r.get::<_, String>(3)?,
                "created_at": r.get::<_, i64>(4)?,
                "last_seen": r.get::<_, i64>(5)?,
                "model": r.get::<_, String>(6)?,
                "os": r.get::<_, String>(7)?,
                "cpu": r.get::<_, String>(8)?,
                "memory_mb": r.get::<_, i64>(9)?,
                "storage_gb": r.get::<_, i64>(10)?,
                "ip": r.get::<_, String>(11)?,
                "region": r.get::<_, String>(12)?,
                "busy": r.get::<_, i64>(13)? != 0,
                "fleet_id": r.get::<_, Option<i64>>(14)?,
                "tenant_id": r.get::<_, String>(15)?,
            }))
        };
        let collected: Vec<serde_json::Value> = match conn.prepare(sql) {
            Ok(mut stmt) => {
                let rows = if paged {
                    stmt.query_map(rusqlite::params![&tenant, limit, offset], map_row)
                } else {
                    stmt.query_map(rusqlite::params![&tenant], map_row)
                };
                match rows {
                    Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
                    Err(_) => Vec::new(),
                }
            }
            Err(_) => Vec::new(),
        };
        (collected, total)
    })
    .await;
    // 在线状态与 busy 以内存为准（busy/last_seen 是批量落库的，可能比内存滞后几秒）
    {
        let clients = state.clients.read();
        let presence = state.rt.presence.lock();
        for row in rows.iter_mut() {
            let Some(id) = row["id"].as_str().map(str::to_string) else {
                continue;
            };
            row["online"] = serde_json::Value::Bool(clients.contains_key(&id));
            if let Some(p) = presence.peek(&id) {
                if let Some(busy) = p.busy {
                    row["busy"] = serde_json::Value::Bool(busy);
                }
                row["last_seen"] = serde_json::Value::from(p.last_seen as i64);
            }
        }
    }
    if paged {
        ok_json(serde_json::json!({
            "ok": true,
            "data": rows,
            "total": total,
            "limit": limit,
            "offset": offset,
        }))
    } else {
        ok_json(serde_json::json!({"ok": true, "data": rows}))
    }
}


// ---------- 紧急控制（管理端直接对在线被控端下发，绕过授权窗口） ----------
#[derive(Deserialize)]
struct EmergencyReq {
    action: String,
    #[serde(default)]
    delay_secs: Option<u32>,
}

/// 合法的紧急动作集合（白名单避免误触发危险命令）
const EMERGENCY_ACTIONS: &[&str] = &["restart", "shutdown", "unlock", "reload", "disconnect"];

async fn api_devices_emergency(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    Json(req): Json<EmergencyReq>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:write") {
        return r;
    }
    if validate_device_id(&id, "被控端 ID").is_err() {
        return bad("无效的被控端设备 ID");
    }
    // 跨租户不可见：设备必须属于当前租户
    let (tenant, dev) = (auth.tenant_id.clone(), id.clone());
    let owned = db_op(&state, move |conn| device_in_tenant(conn, &dev, &tenant)).await;
    if !owned {
        return (StatusCode::NOT_FOUND, "被控端不存在").into_response();
    }
    if !EMERGENCY_ACTIONS.contains(&req.action.as_str()) {
        return bad(format!(
            "未知紧急动作 {}；支持 {}",
            req.action,
            EMERGENCY_ACTIONS.join(", ")
        ));
    }
    // 被控端必须在线（有活跃 WS）
    let online = state.clients.read().contains_key(&id);
    if !online {
        return bad(format!("被控端 {} 当前离线", id));
    }
    let delay = req.delay_secs.unwrap_or(match req.action.as_str() {
        "restart" | "shutdown" => 5,
        _ => 0,
    });
    let msg = WsMsg::Emergency {
        action: req.action.clone(),
        delay_secs: delay,
    };
    let sent = state
        .clients
        .read()
        .get(&id)
        .map(|s| push_msg(&state, s, msg))
        .unwrap_or(false);
    if !sent {
        return bad("下发失败：被控端信令通道写入失败");
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "emergency",
        &auth.subject,
        &id,
        &format!("action={} delay={delay}", req.action),
    )
    .await;
    ok_json(serde_json::json!({
        "ok": true,
        "id": id,
        "action": req.action,
        "delay_secs": delay,
    }))
}

// ---------- 授权列表 ----------
async fn api_grants_list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:read") {
        return r;
    }
    let now = now_epoch() as i64;
    let tenant = auth.tenant_id.clone();
    let rows: Vec<serde_json::Value> = db_op(&state, move |conn| {
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, controller_id, controlled_id, start_at, end_at, revoked,
                    COALESCE(note,''), created_at
             FROM grants WHERE tenant_id=?1 ORDER BY id DESC LIMIT 500",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(rusqlite::params![&tenant], |r| {
            let start: i64 = r.get(3)?;
            let end: i64 = r.get(4)?;
            let revoked: i64 = r.get(5)?;
            let status = if revoked != 0 {
                "revoked"
            } else if end <= now {
                "expired"
            } else if start > now {
                "pending"
            } else {
                "active"
            };
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?,
                "controller_id": r.get::<_, String>(1)?,
                "controlled_id": r.get::<_, String>(2)?,
                "start_at": start,
                "end_at": end,
                "revoked": revoked != 0,
                "status": status,
                "note": r.get::<_, String>(6)?,
                "created_at": r.get::<_, i64>(7)?,
            }))
        }) else {
            return Vec::new();
        };
        rows.filter_map(|r| r.ok()).collect()
    })
    .await;
    ok_json(serde_json::json!({"ok": true, "data": rows}))
}

// ---------- 审计日志 ----------
#[derive(Deserialize)]
struct AuditQuery {
    limit: Option<u32>,
}

async fn api_audit(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(q): Query<AuditQuery>,
) -> Response {
    if let Some(r) = require_scope(&auth, "audit:read") {
        return r;
    }
    let limit = q.limit.unwrap_or(200).min(1000);
    let tenant = auth.tenant_id.clone();
    let rows: Vec<serde_json::Value> = db_op(&state, move |conn| {
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, ts, event, COALESCE(actor,''), COALESCE(peer,''), COALESCE(detail,'')
             FROM audit WHERE tenant_id=?2 ORDER BY id DESC LIMIT ?1",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(rusqlite::params![limit, &tenant], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "event": r.get::<_, String>(2)?,
                "actor": r.get::<_, String>(3)?,
                "peer": r.get::<_, String>(4)?,
                "detail": r.get::<_, String>(5)?,
            }))
        }) else {
            return Vec::new();
        };
        rows.filter_map(|r| r.ok()).collect()
    })
    .await;
    ok_json(serde_json::json!({"ok": true, "data": rows}))
}

// ---------- 出包中心 ----------
async fn api_packages_list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let mut items = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(state.packages_dir.as_str()).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let name = e.file_name().to_string_lossy().to_string();
            if let Ok(md) = e.metadata().await {
                if md.is_file() {
                    items.push(serde_json::json!({
                        "name": name,
                        "size": md.len(),
                        "mtime": md.modified().ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0),
                    }));
                }
            }
        }
    }
    items.sort_by_key(|x| std::cmp::Reverse(x["mtime"].as_i64().unwrap_or(0)));
    ok_json(serde_json::json!({"ok": true, "data": items}))
}

async fn api_package_download(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    // 防目录穿越
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return bad("bad file name");
    }
    let path = std::path::Path::new(state.packages_dir.as_str()).join(&name);
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
    let mut resp = Response::builder()
        .header("content-type", "application/octet-stream")
        .body(body)
        .unwrap();
    // 文件名来自管理员放置的包名，仍做一次安全构造（非法头值不能让 handler panic）
    if let Ok(v) = axum::http::HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        resp.headers_mut().insert("content-disposition", v);
    }
    resp
}

// ---------- 自动更新 ----------
/// GET /api/v1/updater/latest.json：Tauri updater 清单
/// 管理员将 packages_dir/updater-manifest.json 编辑好后即可对全量客户端发版
async fn api_updater_manifest(State(state): State<AppState>) -> Response {
    let path = std::path::Path::new(state.packages_dir.as_str()).join("updater-manifest.json");
    match tokio::fs::read_to_string(&path).await {
        Ok(s) => Response::builder()
            .header("content-type", "application/json")
            .header("cache-control", "no-store")
            .body(Body::from(s))
            .unwrap(),
        Err(_) => (StatusCode::NOT_FOUND, "no updater manifest").into_response(),
    }
}

// ============================================================
// 一键安装 / 公钥下发（公开路由，不走 Basic Auth）
// ============================================================
const INSTALL_PS1: &str = include_str!("../web/install.ps1");

fn unauthorized(msg: &str) -> Response {
    (StatusCode::UNAUTHORIZED, msg.to_string()).into_response()
}

/// 百分号编码路径段（安装包文件名可能含空格/中文）
fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 令牌可用性检查（不消费）：不存在 404、过期/用尽 410
fn token_usable(conn: &Connection, token: &str, now: i64) -> Result<(), (StatusCode, String)> {
    let row: Option<(i64, i64, i64)> = conn
        .query_row(
            "SELECT expires_at, max_uses, used_count FROM enroll_tokens WHERE token=?1",
            rusqlite::params![token],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    match row {
        None => Err((StatusCode::NOT_FOUND, "安装令牌不存在".into())),
        Some((exp, _, _)) if exp <= now => Err((StatusCode::GONE, "安装令牌已过期".into())),
        Some((_, max, used)) if used >= max => Err((StatusCode::GONE, "安装令牌已用完".into())),
        _ => Ok(()),
    }
}

/// 分配不与现有设备冲突的 9 位数字 ID
fn alloc_device_id(conn: &Connection) -> Option<String> {
    use rand::RngCore;
    for _ in 0..16 {
        let mut b = [0u8; 4];
        rand::rngs::OsRng.fill_bytes(&mut b);
        let n = 100_000_000u64 + (u32::from_le_bytes(b) as u64 % 900_000_000);
        let id = n.to_string();
        let exists: bool = conn
            .query_row("SELECT 1 FROM devices WHERE id=?1", rusqlite::params![id], |_| {
                Ok::<_, rusqlite::Error>(true)
            })
            .unwrap_or(false);
        if !exists {
            return Some(id);
        }
    }
    None
}

#[derive(Deserialize)]
struct TokenQuery {
    token: String,
}

/// GET /bootstrap/install.ps1?token=…：返回带服务器地址与令牌的安装脚本
async fn bootstrap_install_ps1(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let now = now_epoch() as i64;
    let token = q.token.clone();
    if let Err((code, msg)) = db_op(&state, move |conn| token_usable(conn, &token, now)).await {
        return (code, msg).into_response();
    }
    let (http, _) = public_bases(&state, &headers);
    let script = INSTALL_PS1
        .replace("__BASE__", &http)
        .replace("__TOKEN__", q.token.trim());
    Response::builder()
        .header("content-type", "text/plain; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Body::from(script))
        .unwrap()
}

#[derive(Deserialize)]
struct ClaimReq {
    token: String,
    #[serde(default)]
    hostname: Option<String>,
}

/// POST /bootstrap/claim：消耗一次性令牌并分配设备 ID
async fn bootstrap_claim(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ClaimReq>,
) -> Response {
    let now = now_epoch() as i64;
    let ip = client_ip(&headers);
    let (http, ws) = public_bases(&state, &headers);
    let token = req.token.trim().to_string();
    let hostname = req.hostname.unwrap_or_default();
    let ip_c = ip.clone();
    // 令牌消费 + 分配 ID + 创建设备必须在同一事务里：旧实现是三条独立语句，
    // ID 分配或插入失败时令牌已经被烧掉，用户只能重新申请。
    let claimed: std::result::Result<String, (StatusCode, String)> = db_op(&state, move |conn| {
        let err = |e: rusqlite::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        let tx = conn.transaction().map_err(err)?;
        // 原子消费：条件更新，影响行数为 0 说明过期/用尽/不存在
        let n = tx
            .execute(
                "UPDATE enroll_tokens SET used_count=used_count+1, used_at=?2, used_ip=?3
                 WHERE token=?1 AND used_count < max_uses AND expires_at > ?2",
                rusqlite::params![&token, now, &ip_c],
            )
            .map_err(err)?;
        if n == 0 {
            return match token_usable(&tx, &token, now) {
                Err((code, msg)) => Err((code, msg)),
                Ok(()) => Err((StatusCode::GONE, "安装令牌已用完".to_string())),
            };
        }
        // 令牌消费 + 分配 ID + 创建设备必须在同一事务里：旧实现是三条独立语句，
        // ID 分配或插入失败时令牌已经被烧掉，用户只能重新申请。
        // 设备归属令牌所在租户（旧令牌 tenant_id 默认 default，行为不变）。
        let tenant: String = tx
            .query_row(
                "SELECT tenant_id FROM enroll_tokens WHERE token=?1",
                rusqlite::params![&token],
                |r| r.get(0),
            )
            .unwrap_or_else(|_| DEFAULT_TENANT.to_string());
        let Some(id) = alloc_device_id(&tx) else {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "设备 ID 分配失败，请重试".to_string(),
            ));
        };
        tx.execute(
            "INSERT INTO devices(id, role, hostname, busy, created_at, last_seen, tenant_id)
             VALUES(?1,'controlled',?2,0,?3,0,?4)",
            rusqlite::params![&id, &hostname, now, &tenant],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(id)
    })
    .await;
    let device_id = match claimed {
        Ok(id) => id,
        Err((code, msg)) => return (code, msg).into_response(),
    };
    audit(
        &state,
        "enroll_claim",
        "bootstrap",
        &device_id,
        &format!("ip={ip}"),
    )
    .await;
    ok_json(serde_json::json!({
        "ok": true,
        "device_id": device_id,
        "server": ws,
        "base": http,
    }))
}

/// GET /bootstrap/agent?token=…：返回 packages_dir 中最新的 Agent 安装包地址
async fn bootstrap_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let now = now_epoch() as i64;
    let token = q.token.clone();
    if let Err((code, msg)) = db_op(&state, move |conn| token_usable(conn, &token, now)).await {
        return (code, msg).into_response();
    }
    let mut best: Option<(String, u64, i64)> = None;
    if let Ok(mut rd) = tokio::fs::read_dir(state.packages_dir.as_str()).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let name = e.file_name().to_string_lossy().to_string();
            let lower = name.to_ascii_lowercase();
            if !lower.ends_with(".exe") || !lower.contains("rebleach") || !lower.contains("agent") {
                continue;
            }
            let Ok(md) = e.metadata().await else { continue };
            if !md.is_file() {
                continue;
            }
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if best.as_ref().map(|(_, _, m)| mtime > *m).unwrap_or(true) {
                best = Some((name, md.len(), mtime));
            }
        }
    }
    let Some((name, size, _)) = best else {
        return (
            StatusCode::NOT_FOUND,
            "服务器 packages 目录下还没有 Rebleach Agent 安装包",
        )
            .into_response();
    };
    let (http, _) = public_bases(&state, &headers);
    let url = format!(
        "{http}/api/v1/updater/download/{}",
        percent_encode_path(&name)
    );
    ok_json(serde_json::json!({
        "ok": true,
        "name": name,
        "size": size,
        "url": url,
    }))
}

#[derive(Deserialize)]
struct AgentKeysQuery {
    id: String,
    ts: i64,
    sig: String,
}

/// GET /agent/ssh-keys?id=&ts=&sig=：被控端凭设备私钥签名拉取授权公钥。
/// 只返回「当前存在有效 grant 的主控端」登记的公钥，撤销授权后自动失效。
async fn agent_ssh_keys(
    State(state): State<AppState>,
    Query(q): Query<AgentKeysQuery>,
) -> Response {
    let now = now_epoch() as i64;
    if (now - q.ts).abs() > 300 {
        return unauthorized("timestamp out of range");
    }
    let msg = format!("rebleach-agent-keys\n{}\n{}", q.id, q.ts);
    let (dev_id, sig) = (q.id.clone(), q.sig.clone());
    let keys: std::result::Result<Vec<serde_json::Value>, (StatusCode, &'static str)> =
        db_op(&state, move |conn| {
            let pk: Option<String> = conn
                .query_row(
                    "SELECT pubkey FROM devices WHERE id=?1",
                    rusqlite::params![&dev_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten();
            let Some(pk) = pk.filter(|p| !p.is_empty()) else {
                return Err((StatusCode::UNAUTHORIZED, "unknown device"));
            };
            if !verify_ed25519(&pk, msg.as_bytes(), &sig) {
                return Err((StatusCode::UNAUTHORIZED, "bad signature"));
            }
            let Ok(mut stmt) = conn.prepare(
                "SELECT DISTINCT k.pubkey, k.comment
                 FROM ssh_keys k
                 JOIN grants g ON g.controller_id = k.controller_id
                 WHERE g.controlled_id = ?1 AND k.revoked = 0 AND g.revoked = 0
                   AND g.start_at <= ?2 AND g.end_at > ?2",
            ) else {
                return Err((StatusCode::INTERNAL_SERVER_ERROR, "db error"));
            };
            Ok(stmt
                .query_map(rusqlite::params![&dev_id, now], |r| {
                    Ok(serde_json::json!({
                        "pubkey": r.get::<_, String>(0)?,
                        "comment": r.get::<_, String>(1)?,
                    }))
                })
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default())
        })
        .await;
    let keys = match keys {
        Ok(k) => k,
        Err((code, msg)) => return (code, msg).into_response(),
    };
    ok_json(serde_json::json!({
        "ok": true,
        "server_time": now,
        "keys": keys,
    }))
}

// ---------- 安装令牌（管理端） ----------
#[derive(Deserialize)]
struct EnrollTokenCreate {
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

async fn api_enroll_tokens_create(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<EnrollTokenCreate>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let ttl = req.ttl_secs.unwrap_or(900).clamp(60, 86_400) as i64;
    let now = now_epoch() as i64;
    let expires = now + ttl;
    let token = random_hex(32);
    let note = req.note.unwrap_or_default();
    let (tok_c, note_c) = (token.clone(), note.clone());
    let tenant = auth.tenant_id.clone();
    let ins = db_op(&state, move |conn| {
        conn.execute(
            "INSERT INTO enroll_tokens(token, note, created_at, expires_at, max_uses, used_count, tenant_id)
             VALUES(?1,?2,?3,?4,1,0,?5)",
            rusqlite::params![&tok_c, &note_c, now, expires, &tenant],
        )
    })
    .await;
    if let Err(e) = ins {
        return bad(e.to_string());
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "enroll_token_create",
        &auth.subject,
        "",
        &format!("ttl={ttl}s note={note}"),
    )
    .await;
    ok_json(serde_json::json!({
        "ok": true,
        "token": token,
        "expires_at": expires,
        "ttl_secs": ttl,
    }))
}

async fn api_enroll_tokens_list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let now = now_epoch() as i64;
    let tenant = auth.tenant_id.clone();
    let rows: Vec<serde_json::Value> = db_op(&state, move |conn| {
        let Ok(mut stmt) = conn.prepare(
            "SELECT token, note, created_at, expires_at, max_uses, used_count, used_at, used_ip
             FROM enroll_tokens WHERE tenant_id=?1 ORDER BY created_at DESC LIMIT 200",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(rusqlite::params![&tenant], |r| {
            let expires: i64 = r.get(3)?;
            let used: i64 = r.get(5)?;
            let max: i64 = r.get(4)?;
            let status = if used >= max {
                "used"
            } else if expires <= now {
                "expired"
            } else {
                "active"
            };
            Ok(serde_json::json!({
                "token": r.get::<_, String>(0)?,
                "note": r.get::<_, String>(1)?,
                "created_at": r.get::<_, i64>(2)?,
                "expires_at": expires,
                "max_uses": max,
                "used_count": used,
                "used_at": r.get::<_, Option<i64>>(6)?,
                "used_ip": r.get::<_, Option<String>>(7)?,
                "status": status,
            }))
        }) else {
            return Vec::new();
        };
        rows.filter_map(|r| r.ok()).collect()
    })
    .await;
    ok_json(serde_json::json!({"ok": true, "data": rows}))
}

/// DELETE /api/v1/enroll-tokens/{token}：作废未使用的安装令牌
async fn api_enroll_tokens_revoke(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(token): Path<String>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let token = token.clone();
    let token_c = token.clone();
    let tenant = auth.tenant_id.clone();
    let deleted = db_op(&state, move |conn| {
        conn.execute(
            "DELETE FROM enroll_tokens WHERE token=?1 AND used_count=0 AND tenant_id=?2",
            rusqlite::params![&token_c, &tenant],
        )
        .unwrap_or(0)
    })
    .await;
    if deleted == 0 {
        return (StatusCode::NOT_FOUND, "令牌不存在或已被使用").into_response();
    }
    let short: String = token.chars().take(10).collect();
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "enroll_token_revoke",
        &auth.subject,
        "",
        &format!("token={short}…"),
    )
    .await;
    ok_json(serde_json::json!({"ok": true}))
}

// ---------- 操作员 SSH 公钥（管理端） ----------
#[derive(Deserialize)]
struct SshKeyCreate {
    controller_id: String,
    pubkey: String,
    #[serde(default)]
    comment: Option<String>,
}

async fn api_ssh_keys_create(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<SshKeyCreate>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    if let Err(e) = validate_device_id(&req.controller_id, "主控端 ID") {
        return bad(e);
    }
    let pubkey = req.pubkey.trim().to_string();
    if let Err(e) = validate_ssh_pubkey(&pubkey) {
        return bad(e);
    }
    let now = now_epoch() as i64;
    // comment 默认取公钥行第三段
    let comment = req.comment.unwrap_or_else(|| {
        pubkey
            .split_whitespace()
            .nth(2)
            .unwrap_or("")
            .to_string()
    });
    let (cid, pk, cm) = (req.controller_id.clone(), pubkey.clone(), comment.clone());
    let tenant = auth.tenant_id.clone();
    let ins: std::result::Result<(i64, bool), String> = db_op(&state, move |conn| {
        // 幂等：同一主控端重复登记同一把公钥时直接返回既有记录
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM ssh_keys
                 WHERE controller_id=?1 AND pubkey=?2 AND revoked=0 AND tenant_id=?3 LIMIT 1",
                rusqlite::params![&cid, &pk, &tenant],
                |r| r.get(0),
            )
            .ok();
        if let Some(id) = existing {
            return Ok((id, true));
        }
        conn.execute(
            "INSERT INTO ssh_keys(controller_id, pubkey, comment, created_at, revoked, tenant_id)
             VALUES(?1,?2,?3,?4,0,?5)",
            rusqlite::params![&cid, &pk, &cm, now, &tenant],
        )
        .map(|_| (conn.last_insert_rowid(), false))
        .map_err(|e| e.to_string())
    })
    .await;
    let id = match ins {
        Ok((id, true)) => {
            return ok_json(serde_json::json!({"ok": true, "id": id, "duplicated": true}));
        }
        Ok((id, false)) => id,
        Err(e) => return bad(e),
    };
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "ssh_key_register",
        &req.controller_id,
        "",
        &format!("key #{id}"),
    )
    .await;
    ok_json(serde_json::json!({"ok": true, "id": id, "duplicated": false}))
}

#[derive(Deserialize)]
struct SshKeyQuery {
    #[serde(default)]
    controller_id: Option<String>,
}

async fn api_ssh_keys_list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(q): Query<SshKeyQuery>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let ctrl = q.controller_id.clone();
    let rows: Vec<serde_json::Value> = db_op(&state, move |conn| {
        fn row_to_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?,
                "controller_id": r.get::<_, String>(1)?,
                "pubkey": r.get::<_, String>(2)?,
                "comment": r.get::<_, String>(3)?,
                "created_at": r.get::<_, i64>(4)?,
                "revoked": r.get::<_, i64>(5)? != 0,
            }))
        }
        let sql = if ctrl.is_some() {
            "SELECT id, controller_id, pubkey, comment, created_at, revoked FROM ssh_keys
             WHERE tenant_id=?1 AND controller_id=?2 ORDER BY id DESC LIMIT 500"
        } else {
            "SELECT id, controller_id, pubkey, comment, created_at, revoked FROM ssh_keys
             WHERE tenant_id=?1 ORDER BY id DESC LIMIT 500"
        };
        let Ok(mut stmt) = conn.prepare(sql) else {
            return Vec::new();
        };
        match ctrl {
            Some(cid) => stmt
                .query_map(rusqlite::params![&tenant, cid], row_to_json)
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default(),
            None => stmt
                .query_map(rusqlite::params![&tenant], row_to_json)
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default(),
        }
    })
    .await;
    ok_json(serde_json::json!({"ok": true, "data": rows}))
}

async fn api_ssh_keys_revoke(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    db_op(&state, move |conn| {
        conn.execute(
            "UPDATE ssh_keys SET revoked=1 WHERE id=?1 AND tenant_id=?2",
            rusqlite::params![id, &tenant],
        )
    })
    .await
    .ok();
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "ssh_key_revoke",
        &auth.subject,
        "",
        &format!("key #{id}"),
    )
    .await;
    ok_json(serde_json::json!({"ok": true}))
}

// ============================================================
// 多租户（tenants）
// ============================================================
fn validate_tenant_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 64 {
        return Err("租户 ID 长度必须 1..=64".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("租户 ID 只允许字母数字 / - / _".into());
    }
    Ok(())
}

fn tenant_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
    let policy: String = r.get(3)?;
    Ok(serde_json::json!({
        "id": r.get::<_, String>(0)?,
        "name": r.get::<_, String>(1)?,
        "status": r.get::<_, String>(2)?,
        "policy": parse_policy_json(&policy),
        "created_at": r.get::<_, i64>(4)?,
    }))
}

#[derive(Deserialize)]
struct TenantCreate {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    policy: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct TenantPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    policy: Option<serde_json::Value>,
}

async fn api_tenants_list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let tenant = auth.tenant_id.clone();
    let all = auth.is_admin();
    let rows: Vec<serde_json::Value> = db_op(&state, move |conn| {
        let (sql, rows) = if all {
            (
                "SELECT id, name, status, policy_json, created_at FROM tenants ORDER BY id",
                Vec::new(),
            )
        } else {
            (
                "SELECT id, name, status, policy_json, created_at FROM tenants WHERE id=?1",
                vec![tenant],
            )
        };
        let Ok(mut stmt) = conn.prepare(sql) else {
            return Vec::new();
        };
        match stmt.query_map(rusqlite::params_from_iter(rows.iter()), tenant_json) {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    })
    .await;
    ok_json(serde_json::json!({"ok": true, "data": rows}))
}

async fn api_tenants_create(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<TenantCreate>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let name = req.name.trim().to_string();
    if name.is_empty() || name.len() > 128 {
        return bad("租户名称长度必须 1..=128");
    }
    let id = req
        .id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("t{}", random_hex(6)));
    if let Err(e) = validate_tenant_id(&id) {
        return bad(e);
    }
    let policy = req.policy.unwrap_or_else(|| serde_json::json!({}));
    if !policy.is_object() {
        return bad("policy 必须是 JSON 对象");
    }
    let created_at = now_epoch() as i64;
    let (id_c, name_c, pol) = (id.clone(), name.clone(), policy.to_string());
    let ins = db_op(&state, move |conn| {
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM tenants WHERE id=?1",
                rusqlite::params![&id_c],
                |_| Ok::<_, rusqlite::Error>(true),
            )
            .unwrap_or(false);
        if exists {
            return Err("租户已存在".to_string());
        }
        conn.execute(
            "INSERT INTO tenants(id, name, status, policy_json, created_at)
             VALUES(?1,?2,'active',?3,?4)",
            rusqlite::params![&id_c, &name_c, pol, created_at],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })
    .await;
    if let Err(e) = ins {
        return if e.contains("已存在") {
            (StatusCode::CONFLICT, e).into_response()
        } else {
            bad(e)
        };
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "tenant_create",
        &auth.subject,
        "",
        &format!("tenant={id}"),
    )
    .await;
    ok_json(serde_json::json!({
        "ok": true,
        "id": id,
        "name": name,
        "status": "active",
        "policy": policy,
        "created_at": created_at,
    }))
}

async fn api_tenant_get(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    if !auth.is_admin() && auth.tenant_id != id {
        return forbidden("无权访问该租户");
    }
    let id_c = id.clone();
    let row: Option<serde_json::Value> = db_op(&state, move |conn| {
        conn.query_row(
            "SELECT id, name, status, policy_json, created_at FROM tenants WHERE id=?1",
            rusqlite::params![&id_c],
            tenant_json,
        )
        .ok()
    })
    .await;
    match row {
        Some(v) => ok_json(serde_json::json!({"ok": true, "data": v})),
        None => (StatusCode::NOT_FOUND, "租户不存在").into_response(),
    }
}

async fn api_tenant_patch(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    Json(req): Json<TenantPatch>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let name = req
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if name.as_ref().map(|n| n.len() > 128).unwrap_or(false) {
        return bad("租户名称过长");
    }
    let status = req.status.map(|s| s.trim().to_ascii_lowercase());
    if let Some(s) = &status
        && s != "active"
        && s != "suspended"
    {
        return bad("status 只支持 active / suspended");
    }
    let policy = req.policy.map(|p| p.to_string());
    if let Some(p) = &policy
        && !p.starts_with('{')
    {
        return bad("policy 必须是 JSON 对象");
    }
    let id_c = id.clone();
    let changed = db_op(&state, move |conn| {
        let mut sets: Vec<String> = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(n) = name {
            sets.push(format!("name=?{}", args.len() + 1));
            args.push(n.into());
        }
        if let Some(s) = status {
            sets.push(format!("status=?{}", args.len() + 1));
            args.push(s.into());
        }
        if let Some(p) = policy {
            sets.push(format!("policy_json=?{}", args.len() + 1));
            args.push(p.into());
        }
        if sets.is_empty() {
            // 空 PATCH：只做存在性检查
            let exists: bool = conn
                .query_row(
                    "SELECT 1 FROM tenants WHERE id=?1",
                    rusqlite::params![id_c],
                    |_| Ok::<_, rusqlite::Error>(true),
                )
                .unwrap_or(false);
            return if exists { 1 } else { 0 };
        }
        let sql = format!(
            "UPDATE tenants SET {} WHERE id=?{}",
            sets.join(", "),
            args.len() + 1
        );
        args.push(id_c.into());
        conn.execute(&sql, rusqlite::params_from_iter(args.iter()))
            .unwrap_or(0)
    })
    .await;
    if changed == 0 {
        return (StatusCode::NOT_FOUND, "租户不存在或无变更").into_response();
    }
    api_tenant_get(State(state), Extension(auth), Path(id)).await
}

async fn api_tenant_delete(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    if id == DEFAULT_TENANT {
        return bad("default 租户不可删除");
    }
    let id_c = id.clone();
    let res: std::result::Result<(), (StatusCode, &'static str)> = db_op(&state, move |conn| {
        let devices: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM devices WHERE tenant_id=?1",
                rusqlite::params![&id_c],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let fleets: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fleets WHERE tenant_id=?1",
                rusqlite::params![&id_c],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if devices > 0 || fleets > 0 {
            return Err((StatusCode::CONFLICT, "租户下仍有设备或编队，无法删除"));
        }
        let n = conn
            .execute("DELETE FROM tenants WHERE id=?1", rusqlite::params![&id_c])
            .unwrap_or(0);
        if n == 0 {
            return Err((StatusCode::NOT_FOUND, "租户不存在"));
        }
        Ok(())
    })
    .await;
    if let Err((code, msg)) = res {
        return (code, msg).into_response();
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "tenant_delete",
        &auth.subject,
        "",
        &format!("tenant={id}"),
    )
    .await;
    ok_json(serde_json::json!({"ok": true}))
}

// ============================================================
// 设备编队（fleets）与策略继承
// ============================================================
#[derive(Deserialize)]
struct FleetCreate {
    name: String,
    #[serde(default)]
    parent_id: Option<i64>,
    #[serde(default)]
    policy: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct FleetPatch {
    #[serde(default)]
    name: Option<String>,
    /// 0 表示提升为根编队
    #[serde(default)]
    parent_id: Option<i64>,
    #[serde(default)]
    policy: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct FleetAssign {
    device_ids: Vec<String>,
}

fn fleet_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
    let policy: String = r.get(3)?;
    Ok(serde_json::json!({
        "id": r.get::<_, i64>(0)?,
        "name": r.get::<_, String>(1)?,
        "parent_id": r.get::<_, Option<i64>>(2)?,
        "policy": parse_policy_json(&policy),
        "created_at": r.get::<_, i64>(4)?,
        "device_count": r.get::<_, i64>(5)?,
    }))
}

/// 编队必须存在于当前租户
fn fleet_exists(conn: &Connection, id: i64, tenant_id: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM fleets WHERE id=?1 AND tenant_id=?2",
        rusqlite::params![id, tenant_id],
        |_| Ok::<_, rusqlite::Error>(true),
    )
    .unwrap_or(false)
}

/// 把 parent 挂到 self 下是否会成环（self 是待移动的编队）
fn fleet_would_cycle(conn: &Connection, tenant_id: &str, self_id: i64, mut parent: i64) -> bool {
    let mut depth = 0;
    loop {
        if parent == self_id {
            return true;
        }
        if depth >= 16 {
            return true;
        }
        depth += 1;
        match conn
            .query_row(
                "SELECT parent_id FROM fleets WHERE id=?1 AND tenant_id=?2",
                rusqlite::params![parent, tenant_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
        {
            Some(p) => parent = p,
            None => return false,
        }
    }
}

async fn api_fleets_list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:read") {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let rows: Vec<serde_json::Value> = db_op(&state, move |conn| {
        let Ok(mut stmt) = conn.prepare(
            "SELECT f.id, f.name, f.parent_id, f.policy_json, f.created_at,
                    (SELECT COUNT(*) FROM devices d WHERE d.fleet_id=f.id)
             FROM fleets f WHERE f.tenant_id=?1 ORDER BY f.id",
        ) else {
            return Vec::new();
        };
        match stmt.query_map(rusqlite::params![&tenant], fleet_json) {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    })
    .await;
    ok_json(serde_json::json!({"ok": true, "data": rows}))
}

async fn api_fleets_create(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<FleetCreate>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:write") {
        return r;
    }
    let name = req.name.trim().to_string();
    if name.is_empty() || name.len() > 128 {
        return bad("编队名称长度必须 1..=128");
    }
    let policy = req.policy.unwrap_or_else(|| serde_json::json!({}));
    if !policy.is_object() {
        return bad("policy 必须是 JSON 对象");
    }
    let tenant = auth.tenant_id.clone();
    let created_at = now_epoch() as i64;
    let (name_c, pol) = (name.clone(), policy.to_string());
    let created: std::result::Result<i64, String> = db_op(&state, move |conn| {
        if let Some(p) = req.parent_id
            && !fleet_exists(conn, p, &tenant)
        {
            return Err("父编队不存在".into());
        }
        conn.execute(
            "INSERT INTO fleets(tenant_id, name, parent_id, policy_json, created_at)
             VALUES(?1,?2,?3,?4,?5)",
            rusqlite::params![&tenant, &name_c, req.parent_id, pol, created_at],
        )
        .map(|_| conn.last_insert_rowid())
        .map_err(|e| e.to_string())
    })
    .await;
    let id = match created {
        Ok(id) => id,
        Err(e) => return bad(e),
    };
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "fleet_create",
        &auth.subject,
        "",
        &format!("fleet #{id} name={name}"),
    )
    .await;
    ok_json(serde_json::json!({
        "ok": true,
        "id": id,
        "name": name,
        "parent_id": req.parent_id,
        "policy": policy,
    }))
}

async fn api_fleet_get(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:read") {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let row: Option<serde_json::Value> = db_op(&state, move |conn| {
        conn.query_row(
            "SELECT f.id, f.name, f.parent_id, f.policy_json, f.created_at,
                    (SELECT COUNT(*) FROM devices d WHERE d.fleet_id=f.id)
             FROM fleets f WHERE f.id=?1 AND f.tenant_id=?2",
            rusqlite::params![id, &tenant],
            fleet_json,
        )
        .ok()
    })
    .await;
    match row {
        Some(v) => ok_json(serde_json::json!({"ok": true, "data": v})),
        None => (StatusCode::NOT_FOUND, "编队不存在").into_response(),
    }
}

async fn api_fleet_patch(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
    Json(req): Json<FleetPatch>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:write") {
        return r;
    }
    let name = req
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if name.as_ref().map(|n| n.len() > 128).unwrap_or(false) {
        return bad("编队名称过长");
    }
    let policy = match req.policy {
        Some(p) if !p.is_object() => return bad("policy 必须是 JSON 对象"),
        Some(p) => Some(p.to_string()),
        None => None,
    };
    let tenant = auth.tenant_id.clone();
    let res: std::result::Result<(), (StatusCode, String)> = db_op(&state, move |conn| {
        if !fleet_exists(conn, id, &tenant) {
            return Err((StatusCode::NOT_FOUND, "编队不存在".into()));
        }
        let new_parent = match req.parent_id {
            Some(0) => Some(None),
            Some(p) => {
                if !fleet_exists(conn, p, &tenant) {
                    return Err((StatusCode::BAD_REQUEST, "父编队不存在".into()));
                }
                if fleet_would_cycle(conn, &tenant, id, p) {
                    return Err((StatusCode::BAD_REQUEST, "编队层级不能成环".into()));
                }
                Some(Some(p))
            }
            None => None,
        };
        let mut sets: Vec<String> = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(n) = name {
            sets.push(format!("name=?{}", args.len() + 1));
            args.push(n.into());
        }
        if let Some(p) = policy {
            sets.push(format!("policy_json=?{}", args.len() + 1));
            args.push(p.into());
        }
        if let Some(p) = new_parent {
            sets.push(format!("parent_id=?{}", args.len() + 1));
            args.push(p.into());
        }
        if sets.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "UPDATE fleets SET {} WHERE id=?{} AND tenant_id=?{}",
            sets.join(", "),
            args.len() + 1,
            args.len() + 2
        );
        args.push(id.into());
        args.push(tenant.clone().into());
        conn.execute(&sql, rusqlite::params_from_iter(args.iter()))
            .map(|_| ())
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
    })
    .await;
    if let Err((code, msg)) = res {
        return (code, msg).into_response();
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "fleet_update",
        &auth.subject,
        "",
        &format!("fleet #{id}"),
    )
    .await;
    api_fleet_get(State(state), Extension(auth), Path(id)).await
}

async fn api_fleet_delete(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:write") {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let res: std::result::Result<(), (StatusCode, String)> = db_op(&state, move |conn| {
        if !fleet_exists(conn, id, &tenant) {
            return Err((StatusCode::NOT_FOUND, "编队不存在".into()));
        }
        let children: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fleets WHERE parent_id=?1 AND tenant_id=?2",
                rusqlite::params![id, &tenant],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if children > 0 {
            return Err((
                StatusCode::CONFLICT,
                "编队下仍有子编队，请先删除或移动子编队".into(),
            ));
        }
        conn.execute(
            "UPDATE devices SET fleet_id=NULL WHERE fleet_id=?1 AND tenant_id=?2",
            rusqlite::params![id, &tenant],
        )
        .ok();
        conn.execute(
            "DELETE FROM fleets WHERE id=?1 AND tenant_id=?2",
            rusqlite::params![id, &tenant],
        )
        .ok();
        Ok(())
    })
    .await;
    if let Err((code, msg)) = res {
        return (code, msg).into_response();
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "fleet_delete",
        &auth.subject,
        "",
        &format!("fleet #{id}"),
    )
    .await;
    ok_json(serde_json::json!({"ok": true}))
}

async fn api_fleet_assign_devices(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
    Json(req): Json<FleetAssign>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:write") {
        return r;
    }
    if req.device_ids.len() > 500 {
        return bad("一次最多分配 500 台设备");
    }
    let tenant = auth.tenant_id.clone();
    let ids = req.device_ids.clone();
    let res: std::result::Result<(usize, Vec<String>), (StatusCode, String)> =
        db_op(&state, move |conn| {
            if !fleet_exists(conn, id, &tenant) {
                return Err((StatusCode::NOT_FOUND, "编队不存在".into()));
            }
            let tx = conn
                .transaction()
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let mut assigned = 0usize;
            let mut missing = Vec::new();
            {
                let mut stmt = tx
                    .prepare("UPDATE devices SET fleet_id=?1 WHERE id=?2 AND tenant_id=?3")
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                for dev in &ids {
                    match stmt.execute(rusqlite::params![id, dev, &tenant]) {
                        Ok(n) if n > 0 => assigned += 1,
                        Ok(_) => missing.push(dev.clone()),
                        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
                    }
                }
            }
            tx.commit()
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok((assigned, missing))
        })
        .await;
    let (assigned, missing) = match res {
        Ok(v) => v,
        Err((code, msg)) => return (code, msg).into_response(),
    };
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "fleet_assign",
        &auth.subject,
        "",
        &format!("fleet #{id} devices={assigned}"),
    )
    .await;
    ok_json(serde_json::json!({
        "ok": true,
        "assigned": assigned,
        "not_found": missing,
    }))
}

async fn api_fleet_unassign_device(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path((id, device_id)): Path<(i64, String)>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:write") {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let n = db_op(&state, move |conn| {
        conn.execute(
            "UPDATE devices SET fleet_id=NULL
             WHERE id=?1 AND fleet_id=?2 AND tenant_id=?3",
            rusqlite::params![&device_id, id, &tenant],
        )
        .unwrap_or(0)
    })
    .await;
    if n == 0 {
        return (StatusCode::NOT_FOUND, "设备不在该编队中").into_response();
    }
    ok_json(serde_json::json!({"ok": true}))
}

async fn api_fleet_policy(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(r) = require_scope(&auth, "devices:read") {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let out: Option<serde_json::Value> = db_op(&state, move |conn| {
        if !fleet_exists(conn, id, &tenant) {
            return None;
        }
        Some(resolve_policy(conn, &tenant, Some(id)))
    })
    .await;
    match out {
        Some(p) => ok_json(serde_json::json!({
            "ok": true,
            "fleet_id": id,
            "tenant_id": auth.tenant_id,
            "policy": p,
        })),
        None => (StatusCode::NOT_FOUND, "编队不存在").into_response(),
    }
}

// ============================================================
// 会话与一次性票据（sessions / session_tickets）
// ============================================================
#[derive(Deserialize)]
struct SessionCreate {
    device_id: String,
    #[serde(default)]
    controller_id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct PageQuery {
    limit: Option<u32>,
    offset: Option<u32>,
}

fn session_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
    let snap: String = r.get(6)?;
    Ok(serde_json::json!({
        "id": r.get::<_, String>(0)?,
        "tenant_id": r.get::<_, String>(1)?,
        "device_id": r.get::<_, String>(2)?,
        "controller_id": r.get::<_, Option<String>>(3)?,
        "kind": r.get::<_, String>(4)?,
        "state": r.get::<_, String>(5)?,
        "policy_snapshot": parse_policy_json(&snap),
        "created_at": r.get::<_, i64>(7)?,
        "ended_at": r.get::<_, Option<i64>>(8)?,
    }))
}

const SESSION_COLS: &str = "id, tenant_id, device_id, controller_id, kind, state, policy_snapshot, created_at, ended_at";

async fn api_sessions_create(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<SessionCreate>,
) -> Response {
    if let Some(r) = require_scope(&auth, "sessions:control") {
        return r;
    }
    if let Err(e) = validate_device_id(&req.device_id, "设备 ID") {
        return bad(e);
    }
    let kind = req.kind.unwrap_or_else(|| "webrtc".to_string());
    if kind.len() > 32 || !kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return bad("kind 只允许字母数字 / -（最长 32）");
    }
    let tenant = auth.tenant_id.clone();
    let device = req.device_id.clone();
    let controller = req.controller_id.clone();
    let id = format!("s{}", random_hex(12));
    let id_c = id.clone();
    let created_at = now_epoch() as i64;
    let out: std::result::Result<serde_json::Value, (StatusCode, String)> =
        db_op(&state, move |conn| {
            if !device_in_tenant(conn, &device, &tenant) {
                return Err((StatusCode::NOT_FOUND, "设备不存在".into()));
            }
            let fleet: Option<i64> = conn
                .query_row(
                    "SELECT fleet_id FROM devices WHERE id=?1",
                    rusqlite::params![&device],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            let snapshot = resolve_policy(conn, &tenant, fleet).to_string();
            conn.execute(
                "INSERT INTO sessions(id, tenant_id, device_id, controller_id, kind, state,
                    policy_snapshot, created_at)
                 VALUES(?1,?2,?3,?4,?5,'active',?6,?7)",
                rusqlite::params![&id_c, &tenant, &device, &controller, &kind, snapshot, created_at],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok(serde_json::json!({
                "id": id_c,
                "tenant_id": tenant,
                "device_id": device,
                "controller_id": controller,
                "kind": kind,
                "state": "active",
                "policy_snapshot": parse_policy_json(&snapshot),
                "created_at": created_at,
                "ended_at": serde_json::Value::Null,
            }))
        })
        .await;
    let data = match out {
        Ok(v) => v,
        Err((code, msg)) => return (code, msg).into_response(),
    };
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "session_create",
        &auth.subject,
        &req.device_id,
        &format!("session={id}"),
    )
    .await;
    ok_json(serde_json::json!({"ok": true, "data": data}))
}

async fn api_sessions_list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(q): Query<PageQuery>,
) -> Response {
    if let Some(r) = require_scope(&auth, "sessions:control") {
        return r;
    }
    let limit = q.limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT) as i64;
    let offset = q.offset.unwrap_or(0) as i64;
    let tenant = auth.tenant_id.clone();
    let (rows, total): (Vec<serde_json::Value>, i64) = db_op(&state, move |conn| {
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE tenant_id=?1",
                rusqlite::params![&tenant],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions WHERE tenant_id=?1
             ORDER BY created_at DESC LIMIT ?2 OFFSET ?3"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return (Vec::new(), total);
        };
        match stmt.query_map(rusqlite::params![&tenant, limit, offset], session_json) {
            Ok(rows) => (rows.filter_map(|r| r.ok()).collect(), total),
            Err(_) => (Vec::new(), total),
        }
    })
    .await;
    ok_json(serde_json::json!({
        "ok": true,
        "data": rows,
        "total": total,
        "limit": limit,
        "offset": offset,
    }))
}

async fn api_session_get(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = require_scope(&auth, "sessions:control") {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let row: Option<serde_json::Value> = db_op(&state, move |conn| {
        conn.query_row(
            &format!("SELECT {SESSION_COLS} FROM sessions WHERE id=?1 AND tenant_id=?2"),
            rusqlite::params![&id, &tenant],
            session_json,
        )
        .ok()
    })
    .await;
    match row {
        Some(v) => ok_json(serde_json::json!({"ok": true, "data": v})),
        None => (StatusCode::NOT_FOUND, "会话不存在").into_response(),
    }
}

async fn api_session_end(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = require_scope(&auth, "sessions:control") {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let now = now_epoch() as i64;
    let id_c = id.clone();
    let rows = db_op(&state, move |conn| {
        conn.execute(
            "UPDATE sessions SET state='ended', ended_at=?1
             WHERE id=?2 AND tenant_id=?3 AND state='active'",
            rusqlite::params![now, &id_c, &tenant],
        )
        .unwrap_or(0)
    })
    .await;
    if rows == 0 {
        // 已结束/不存在：区分返回，保证幂等调用可读
        let exists = api_session_get(
            State(state.clone()),
            Extension(auth.clone()),
            Path(id.clone()),
        )
        .await;
        let status = exists.status();
        if status == StatusCode::NOT_FOUND {
            return exists;
        }
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "session_end",
        &auth.subject,
        "",
        &format!("session={id}"),
    )
    .await;
    ok_json(serde_json::json!({"ok": true, "id": id, "state": "ended", "ended_at": now}))
}

/// 票据签发请求体：`{ "mode": "view" | "record" }`，可省略（默认 view）
#[derive(Debug, Default, Deserialize)]
struct TicketRequest {
    #[serde(default)]
    mode: Option<String>,
}

/// 签发一次性票据：30s TTL，绑定 tenant/session/device/subject，明文只返回一次。
/// body 可选（旧调用方直接 POST 空体），mode 默认 view。
async fn api_session_ticket(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Some(r) = require_scope(&auth, "sessions:control") {
        return r;
    }
    // 空体 / 非法 JSON 都按默认 view 处理，保证旧客户端零改动
    let mode = if body.is_empty() {
        TicketMode::View
    } else {
        match serde_json::from_slice::<TicketRequest>(&body) {
            Ok(req) => match req.mode.as_deref() {
                None => TicketMode::View,
                Some(m) => match TicketMode::parse(m) {
                    Some(m) => m,
                    None => return bad("mode 只支持 view / record"),
                },
            },
            Err(_) => return bad("请求体必须是 JSON：{\"mode\":\"view|record\"}"),
        }
    };
    let tenant = auth.tenant_id.clone();
    let subject = auth.subject.clone();
    let id_c = id.clone();
    let out: std::result::Result<(String, i64, String), (StatusCode, String)> =
        db_op(&state, move |conn| {
            let sess = conn
                .query_row(
                    "SELECT device_id, state FROM sessions WHERE id=?1 AND tenant_id=?2",
                    rusqlite::params![&id_c, &tenant],
                    |r| Ok::<_, rusqlite::Error>((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .map_err(|_| (StatusCode::NOT_FOUND, "会话不存在".to_string()))?;
            if sess.1 != "active" {
                return Err((StatusCode::CONFLICT, "会话已结束".to_string()));
            }
            let (token, expires_at) = issue_session_ticket(
                conn,
                &id_c,
                &tenant,
                &sess.0,
                &subject,
                SESSION_TICKET_TTL_SECS,
                mode,
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok((token, expires_at, sess.0))
        })
        .await;
    let (ticket, expires_at, device_id) = match out {
        Ok(v) => v,
        Err((code, msg)) => return (code, msg).into_response(),
    };
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "session_ticket",
        &auth.subject,
        &device_id,
        &format!(
            "session={id} mode={} ttl={SESSION_TICKET_TTL_SECS}s",
            mode.as_str()
        ),
    )
    .await;
    let ws_url = public_bases(&state, &headers).1;
    ok_json(serde_json::json!({
        "ok": true,
        "ticket": ticket,
        "session_id": id,
        "device_id": device_id,
        "tenant_id": auth.tenant_id,
        "subject": auth.subject,
        "mode": mode.as_str(),
        "ttl_secs": SESSION_TICKET_TTL_SECS,
        "expires_at": expires_at,
        "ws_url": ws_url,
    }))
}

// ============================================================
// 管理 API token（api_tokens）
// ============================================================
#[derive(Deserialize)]
struct ApiTokenCreate {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    expires_in_secs: Option<u64>,
}

async fn api_tokens_create(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<ApiTokenCreate>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let name = req.name.unwrap_or_default().trim().to_string();
    if name.len() > 128 {
        return bad("name 最长 128");
    }
    let role = match req.role.as_deref() {
        None => ApiRole::Viewer,
        Some(r) => match ApiRole::parse(r) {
            Some(r) => r,
            None => return bad("role 只支持 admin / operator / viewer"),
        },
    };
    let scopes = match req.scopes {
        Some(list) => {
            for s in &list {
                if !KNOWN_SCOPES.contains(&s.as_str()) {
                    return bad(format!("未知 scope {s}"));
                }
            }
            list
        }
        None => role.default_scopes(),
    };
    if scopes.is_empty() {
        return bad("scopes 不能为空");
    }
    let now = now_epoch() as i64;
    let expires_at = req
        .expires_in_secs
        .map(|s| now + s.clamp(60, 365 * 86_400) as i64);
    let id = random_hex(8);
    let secret = random_hex(24);
    let plaintext = format!("rbt_{id}_{secret}");
    let hash = api_token_hash(&id, &secret);
    let tenant = auth.tenant_id.clone();
    let scopes_str = scopes.join(",");
    let (id_c, name_c, role_c, scopes_c, tenant_c) = (
        id.clone(),
        name.clone(),
        role.as_str().to_string(),
        scopes_str.clone(),
        tenant.clone(),
    );
    let ins = db_op(&state, move |conn| {
        conn.execute(
            "INSERT INTO api_tokens(id, tenant_id, name, token_hash, role, scopes,
                created_at, expires_at, revoked)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0)",
            rusqlite::params![id_c, tenant_c, name_c, hash, role_c, scopes_c, now, expires_at],
        )
    })
    .await;
    if let Err(e) = ins {
        return bad(e.to_string());
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "token_create",
        &auth.subject,
        "",
        &format!("token={id} role={} scopes={scopes_str}", role.as_str()),
    )
    .await;
    // 明文只在创建响应里出现一次
    ok_json(serde_json::json!({
        "ok": true,
        "id": id,
        "token": plaintext,
        "name": name,
        "role": role.as_str(),
        "scopes": scopes,
        "expires_at": expires_at,
    }))
}

async fn api_tokens_list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let now = now_epoch() as i64;
    let rows: Vec<serde_json::Value> = db_op(&state, move |conn| {
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, name, role, scopes, created_at, expires_at, revoked, last_used_at
             FROM api_tokens WHERE tenant_id=?1 ORDER BY created_at DESC LIMIT 500",
        ) else {
            return Vec::new();
        };
        match stmt.query_map(rusqlite::params![&tenant], |r| {
            let expires: Option<i64> = r.get(5)?;
            let revoked: i64 = r.get(6)?;
            let scopes: String = r.get(3)?;
            let status = if revoked != 0 {
                "revoked"
            } else if expires.map(|e| e <= now).unwrap_or(false) {
                "expired"
            } else {
                "active"
            };
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "role": r.get::<_, String>(2)?,
                "scopes": scopes.split(',').filter(|s| !s.is_empty()).collect::<Vec<_>>(),
                "created_at": r.get::<_, i64>(4)?,
                "expires_at": expires,
                "revoked": revoked != 0,
                "status": status,
                "last_used_at": r.get::<_, Option<i64>>(7)?,
            }))
        }) {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    })
    .await;
    ok_json(serde_json::json!({"ok": true, "data": rows}))
}

async fn api_tokens_revoke(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = require_admin(&auth) {
        return r;
    }
    let tenant = auth.tenant_id.clone();
    let id_c = id.clone();
    let n = db_op(&state, move |conn| {
        conn.execute(
            "UPDATE api_tokens SET revoked=1 WHERE id=?1 AND tenant_id=?2",
            rusqlite::params![&id_c, &tenant],
        )
        .unwrap_or(0)
    })
    .await;
    if n == 0 {
        return (StatusCode::NOT_FOUND, "token 不存在").into_response();
    }
    audit_in(
        &state,
        Some(&auth.tenant_id),
        "token_revoke",
        &auth.subject,
        "",
        &format!("token={id}"),
    )
    .await;
    ok_json(serde_json::json!({"ok": true, "id": id, "revoked": true}))
}

// ============================================================
// 管理端网页（内嵌静态页，复用 Basic Auth）
// ============================================================
async fn admin_root() -> Response {
    axum::response::Redirect::to("/admin/devices").into_response()
}

macro_rules! admin_page {
    ($name:ident, $file:literal) => {
        async fn $name() -> axum::response::Html<&'static str> {
            axum::response::Html(include_str!($file))
        }
    };
}
admin_page!(page_devices, "../web/devices.html");
admin_page!(page_grants, "../web/grants.html");
admin_page!(page_packages, "../web/packages.html");
admin_page!(page_audit, "../web/audit.html");
admin_page!(page_access, "../web/access.html");
// Web 只读查看端：页面本身不含机密（凭据是一次性票据），因此不加 Basic 鉴权
admin_page!(page_viewer, "../web/viewer.html");

// ============================================================
// 统一鉴权中间件（保护 /api/v1/* 与 /admin/*）
// Basic 管理员 → default 租户 admin（行为与旧版一致）
// Bearer rbt_* → api_tokens 表，租户/角色/scopes 全部来自 token 记录
// ============================================================
use axum::middleware;

fn basic_auth_context(state: &AppState, b64: &str) -> Option<AuthContext> {
    let decoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).ok()?;
    let s = String::from_utf8_lossy(&decoded);
    let (u, p) = s.split_once(':')?;
    if const_eq(u, &state.admin.0) && const_eq(p, &state.admin.1) {
        Some(AuthContext::basic_admin(u))
    } else {
        None
    }
}

/// Bearer token 校验：库内只有 hash，按 id 取出后做常量时间比较
async fn bearer_auth_context(state: &AppState, raw: &str) -> Option<AuthContext> {
    let (id, secret) = parse_api_token(raw)?;
    let id_c = id.to_string();
    let expect = api_token_hash(id, secret);
    let now = now_epoch() as i64;
    let found = db_op(state, move |conn| {
        conn.query_row(
            "SELECT tenant_id, role, scopes, revoked, expires_at, token_hash
             FROM api_tokens WHERE id=?1",
            rusqlite::params![&id_c],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .ok()
    })
    .await;

    let (tenant_id, role, scopes, revoked, expires_at, stored_hash) = found?;
    if revoked != 0 {
        return None;
    }
    if let Some(exp) = expires_at
        && exp <= now
    {
        return None;
    }
    if !const_eq(&stored_hash, &expect) {
        return None;
    }
    // 命中才更新 last_used_at（60s 采样，避免每个请求都写库）
    let id_c = id.to_string();
    db_op(state, move |conn| {
        conn.execute(
            "UPDATE api_tokens SET last_used_at=?2
             WHERE id=?1 AND (last_used_at IS NULL OR last_used_at < ?3)",
            rusqlite::params![&id_c, now, now - 60],
        )
        .ok()
    })
    .await;
    let role = ApiRole::parse(&role).unwrap_or(ApiRole::Viewer);
    let scopes: Vec<String> = scopes
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    Some(AuthContext {
        tenant_id,
        subject: format!("token:{id}"),
        role,
        scopes,
        auth_kind: AuthKind::Bearer,
    })
}

async fn auth_middleware(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut req: axum::http::Request<Body>,
    next: middleware::Next,
) -> Response {
    if let Some(raw) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(rest) = raw.strip_prefix("Basic ") {
            if let Some(ctx) = basic_auth_context(&state, rest) {
                req.extensions_mut().insert(ctx);
                return next.run(req).await;
            }
        } else if let Some(rest) = raw.strip_prefix("Bearer ")
            && let Some(ctx) = bearer_auth_context(&state, rest.trim()).await
        {
            req.extensions_mut().insert(ctx);
            return next.run(req).await;
        }
    }
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header("www-authenticate", "Basic realm=\"rebleach-admin\"")
        .body(Body::from("auth required"))
        .unwrap()
}

// ============================================================
// Main
// ============================================================
/// 管理员凭据启动校验：默认口令是公开文档里写明的，直接放行等于把管理端交出去
fn check_admin_credentials(user: &str, pass: &str, allow_insecure: bool) -> Result<()> {
    if allow_insecure {
        warn!("--allow-insecure-defaults 已开启：跳过管理员口令强度校验（仅限本地开发）");
        return Ok(());
    }
    if user == "admin" && pass == "admin" {
        bail!(
            "拒绝启动：管理员口令仍为默认值 admin/admin。\
             请通过 --admin-pass 指定强口令（或设置 REBLEACH_ADMIN_PASS，见 README），\
             本地临时调试可加 --allow-insecure-defaults"
        );
    }
    if pass.len() < 8 {
        warn!("管理员口令长度 {} < 8，建议更换为更长的随机口令", pass.len());
    }
    Ok(())
}

/// 优雅停机信号：Ctrl-C 或 SIGTERM（systemd/docker stop 都发 SIGTERM）
async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            // 收不到信号时永久等待，避免误触发停机
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                warn!("注册 SIGTERM 失败: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    info!("收到停机信号，停止接收新连接并落盘在线状态");
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    check_admin_credentials(&cli.admin_user, &cli.admin_pass, cli.allow_insecure_defaults)?;

    // DB
    let conn = Connection::open(&cli.db).with_context(|| format!("打开数据库 {} 失败", cli.db))?;
    db_init(&conn)?;
    std::fs::create_dir_all(&cli.packages_dir).ok();
    let limits = Limits {
        max_clients: cli.max_clients.max(1),
        ws_queue: cli.ws_queue.max(1),
        // 过小的帧上限会让所有注册报文都被拒，这里兜一个下限
        ws_max_frame: cli.ws_max_frame.max(8 * 1024),
        register_per_min: cli.register_per_min,
        presence_flush_ms: cli.presence_flush_ms.max(200),
    };
    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        clients: Arc::new(RwLock::new(HashMap::new())),
        viewers: Arc::new(RwLock::new(HashMap::new())),
        admin: Arc::new((cli.admin_user, cli.admin_pass)),
        packages_dir: Arc::new(cli.packages_dir),
        turn: Arc::new((cli.turn_url, cli.turn_secret, cli.turn_ttl)),
        public_url: Arc::new(cli.public_url),
        rt: Arc::new(Runtime::new(limits)),
        ai: Arc::new(AiAuditConfig {
            token: cli.ai_audit_token,
            max_batch: cli.ai_audit_max_batch.max(1),
            max_body: cli.ai_audit_max_body.max(64 * 1024),
        }),
    };

    // 上次进程异常退出时 busy 会残留为 1，管理端会一直显示「连接中」。
    // 启动先把所有设备标记为空闲，真实状态由心跳重新上报。
    {
        let st = state.clone();
        let n = db_op(&st, |conn| {
            conn.execute("UPDATE devices SET busy=0 WHERE busy<>0", [])
                .unwrap_or(0)
        })
        .await;
        if n > 0 {
            info!("启动清理：{n} 台设备的残留 busy 状态已重置");
        }
        // WAL 启动时做一次 checkpoint，避免 -wal 文件无限增长
        db_op(&st, |conn| {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
        })
        .await;
    }
    info!(
        "限额：max_clients={} ws_queue={} ws_max_frame={}B register_per_min={} presence_flush={}ms",
        state.rt.limits.max_clients,
        state.rt.limits.ws_queue,
        state.rt.limits.ws_max_frame,
        state.rt.limits.register_per_min,
        state.rt.limits.presence_flush_ms
    );
    if state.ai.enabled() {
        info!(
            "AI 审计接收端已启用：POST /api/v1/ai/audit（Bearer 鉴权，单批≤{} 条，请求体≤{}B）",
            state.ai.max_batch, state.ai.max_body
        );
    } else {
        info!("AI 审计接收端未启用（未配置 --ai-audit-token / REBLEACH_AI_AUDIT_TOKEN，端点返回 503）");
    }

    // 在线状态批量落库任务：把每设备一次 fsync 变成每批一次事务
    {
        let state = state.clone();
        tokio::spawn(async move {
            let every = Duration::from_millis(state.rt.limits.presence_flush_ms);
            loop {
                tokio::time::sleep(every).await;
                let n = flush_presence(&state).await;
                if n > 0 {
                    trace_flush(n);
                }
            }
        });
    }

    // 窗口到期扫描任务：每 1s 找出过期 grant，主动驱逐两端
    {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let now = now_epoch() as i64;
                let expired: Vec<(i64, String, String)> = db_op(&state, move |conn| {
                    let Ok(mut stmt) = conn.prepare(
                        "SELECT id, controller_id, controlled_id FROM grants
                         WHERE revoked=0 AND end_at <= ?1",
                    ) else {
                        return Vec::new();
                    };
                    let Ok(rows) = stmt.query_map([now], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    }) else {
                        return Vec::new();
                    };
                    rows.filter_map(|r| r.ok()).collect()
                })
                .await;
                for (id, c, t) in expired {
                    db_op(&state, move |conn| {
                        conn.execute("UPDATE grants SET revoked=1 WHERE id=?", [id])
                    })
                    .await
                    .ok();
                    audit(&state, "grant_expire", &c, &t, &format!("grant #{id}")).await;
                    {
                        let clients = state.clients.read();
                        if let Some(s) = clients.get(&c) {
                            push_msg(
                                &state,
                                s,
                                WsMsg::Evict {
                                    peer: t.clone(),
                                    reason: "window_expired".into(),
                                },
                            );
                        }
                        if let Some(s) = clients.get(&t) {
                            push_msg(
                                &state,
                                s,
                                WsMsg::Evict {
                                    peer: c.clone(),
                                    reason: "window_expired".into(),
                                },
                            );
                        }
                    }
                    info!("grant {id} ({c}→{t}) 已过期，驱逐两端");
                }
            }
        });
    }

    // API 子路由（带 Basic Auth 保护）
    let app = build_app(state.clone());

    let listener = tokio::net::TcpListener::bind(&cli.addr)
        .await
        .with_context(|| format!("监听 {} 失败", cli.addr))?;
    info!(
        "Rebleach 信令服务启动 -> ws://{}/ws   http://{}/api/v1   管理端 http://{}/admin/",
        cli.addr, cli.addr, cli.addr
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // 停机收尾：把内存里的在线状态落库，并合并 WAL
    let flushed = flush_presence(&state).await;
    db_op(&state, |conn| {
        let _ = conn.execute("UPDATE devices SET busy=0 WHERE busy<>0", []);
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    })
    .await;
    let c = &state.rt.counters;
    info!(
        "服务已停止：落库在线状态 {flushed} 条；累计 ws_accepted={} ws_rejected={} 丢弃消息={} 审计失败={}",
        c.ws_accepted.load(Ordering::Relaxed),
        c.ws_rejected.load(Ordering::Relaxed),
        c.outbound_dropped.load(Ordering::Relaxed),
        c.audit_failures.load(Ordering::Relaxed),
    );
    Ok(())
}

fn trace_flush(n: usize) {
    tracing::trace!("在线状态批量落库 {n} 条");
}

/// 构建 HTTP 路由（信令 WS + 管理 REST + 自动更新）。
/// 提取为独立函数以便集成测试直接构造 AppState 后调用。
fn build_app(state: AppState) -> Router {
    // API 子路由（统一鉴权：Basic 管理员或 Bearer token）
    let api = Router::new()
        .route("/grants", post(api_grants_create).get(api_grants_list))
        // 只允许 DELETE：撤销是写操作，若同时接受 GET，浏览器会自动回发 Basic Auth
        // 凭据，一个 <img src="…/api/v1/grants/1"> 就能撤销授权（CSRF）。
        .route("/grants/{id}", delete(api_grants_revoke))
        .route("/devices", get(api_devices))
        .route("/devices/{id}/emergency", post(api_devices_emergency))
        .route("/policy", get(api_policy))
        .route("/audit", get(api_audit))
        .route("/status", get(api_status))
        .route("/packages", get(api_packages_list))
        .route("/packages/{name}", get(api_package_download))
        .route(
            "/enroll-tokens",
            post(api_enroll_tokens_create).get(api_enroll_tokens_list),
        )
        .route(
            "/enroll-tokens/{token}",
            axum::routing::delete(api_enroll_tokens_revoke),
        )
        .route(
            "/ssh-keys",
            post(api_ssh_keys_create).get(api_ssh_keys_list),
        )
        .route("/ssh-keys/{id}", axum::routing::delete(api_ssh_keys_revoke))
        // 多租户
        .route(
            "/tenants",
            post(api_tenants_create).get(api_tenants_list),
        )
        .route(
            "/tenants/{id}",
            get(api_tenant_get)
                .patch(api_tenant_patch)
                .delete(api_tenant_delete),
        )
        // 设备编队
        .route("/fleets", post(api_fleets_create).get(api_fleets_list))
        .route(
            "/fleets/{id}",
            get(api_fleet_get)
                .patch(api_fleet_patch)
                .delete(api_fleet_delete),
        )
        .route("/fleets/{id}/devices", post(api_fleet_assign_devices))
        .route(
            "/fleets/{id}/devices/{device_id}",
            delete(api_fleet_unassign_device),
        )
        .route("/fleets/{id}/policy", get(api_fleet_policy))
        // 会话与一次性票据
        .route("/sessions", post(api_sessions_create).get(api_sessions_list))
        .route("/sessions/{id}", get(api_session_get))
        .route("/sessions/{id}/end", post(api_session_end))
        .route("/sessions/{id}/ticket", post(api_session_ticket))
        // 管理 API token
        .route("/tokens", post(api_tokens_create).get(api_tokens_list))
        .route("/tokens/{id}", delete(api_tokens_revoke))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    // 管理端网页（同样鉴权保护；浏览器会弹 Basic 登录框）
    let admin = Router::new()
        .route("/", get(admin_root))
        .route("/devices", get(page_devices))
        .route("/grants", get(page_grants))
        .route("/packages", get(page_packages))
        .route("/audit", get(page_audit))
        .route("/access", get(page_access))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    Router::new()
        .route("/ws", get(ws_upgrade))
        .route("/health", get(health))
        // Web 只读查看端（凭据为 URL/Bearer 里的一次性票据，页面本身公开）
        .route("/viewer", get(page_viewer))
        // 一键安装与设备公钥拉取：公开访问（令牌/设备签名自校验）
        .route("/bootstrap/install.ps1", get(bootstrap_install_ps1))
        .route("/bootstrap/claim", post(bootstrap_claim))
        .route("/bootstrap/agent", get(bootstrap_agent))
        .route("/agent/ssh-keys", get(agent_ssh_keys))
        // 自动更新：公开访问（包完整性由 minisign 签名校验，无需 Basic Auth）
        .route("/api/v1/updater/latest.json", get(api_updater_manifest))
        .route("/api/v1/updater/download/{name}", get(api_package_download))
        // AI 审计接收端：Bearer token 鉴权（不是管理端 Basic Auth），
        // 因此不能放进带 admin_middleware 的 api 子路由；请求体上限单独设置
        .route(
            "/api/v1/ai/audit",
            post(ai_audit_ingest).layer(axum::extract::DefaultBodyLimit::max(state.ai.max_body)),
        )
        .nest("/api/v1", api)
        .nest("/admin", admin)
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    /// 测试用限额：不限注册速率，落库间隔短一些便于验证批量逻辑
    fn test_limits() -> Limits {
        Limits {
            max_clients: 64,
            ws_queue: 8,
            ws_max_frame: 262_144,
            register_per_min: 0,
            presence_flush_ms: 50,
        }
    }

    /// 构造测试用 AppState：内存 SQLite + 独立临时 packages 目录 + 固定管理员凭据
    fn test_state() -> AppState {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let conn = Connection::open_in_memory().unwrap();
        db_init(&conn).unwrap();
        let tmp = std::env::temp_dir().join(format!("rebleach-test-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&tmp).ok();
        AppState {
            db: Arc::new(Mutex::new(conn)),
            clients: Arc::new(RwLock::new(HashMap::new())),
            viewers: Arc::new(RwLock::new(HashMap::new())),
            admin: Arc::new(("admin".to_string(), "secret".to_string())),
            packages_dir: Arc::new(tmp.to_string_lossy().to_string()),
            turn: Arc::new((String::new(), String::new(), 0)),
            public_url: Arc::new(String::new()),
            rt: Arc::new(Runtime::new(test_limits())),
            ai: Arc::new(AiAuditConfig {
                token: "ai-test-token".to_string(),
                max_batch: 8,
                max_body: 64 * 1024,
            }),
        }
    }

    fn basic_auth_header() -> String {
        let raw = format!("admin:secret");
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, raw);
        format!("Basic {b64}")
    }

    /// 创建授权的前置条件：被控端必须已在设备库中，且 ID 为纯数字
    fn seed_controlled(state: &AppState, id: &str) {
        let conn = state.db.lock();
        conn.execute(
            "INSERT INTO devices(id, role, created_at, last_seen) VALUES(?1,'controlled',0,0)",
            rusqlite::params![id],
        )
        .unwrap();
    }

    async fn get(state: AppState, path: &str, auth: bool) -> (StatusCode, Vec<u8>) {
        let app = build_app(state);
        let mut req = Request::builder().uri(path).method("GET");
        if auth {
            req = req.header("authorization", basic_auth_header());
        }
        let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes)
    }

    async fn delete(state: AppState, path: &str, auth: bool) -> (StatusCode, Vec<u8>) {
        let app = build_app(state);
        let mut req = Request::builder().uri(path).method("DELETE");
        if auth {
            req = req.header("authorization", basic_auth_header());
        }
        let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes)
    }

    async fn post_json(
        state: AppState,
        path: &str,
        body: &str,
        auth: bool,
    ) -> (StatusCode, Vec<u8>) {
        let app = build_app(state);
        let mut req = Request::builder()
            .uri(path)
            .method("POST")
            .header("content-type", "application/json");
        if auth {
            req = req.header("authorization", basic_auth_header());
        }
        let resp = app
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes)
    }

    #[tokio::test]
    async fn health_endpoint() {
        let (status, body) = get(test_state(), "/health", false).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"ok");
    }

    #[tokio::test]
    async fn devices_requires_auth() {
        let (status, _) = get(test_state(), "/api/v1/devices", false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn devices_returns_empty_list() {
        let (status, body) = get(test_state(), "/api/v1/devices", true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert!(v["data"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn grants_create_and_list() {
        let state = test_state();
        seed_controlled(&state, "200000002");
        let body = serde_json::json!({
            "controller_id": "100000001",
            "controlled_id": "200000002",
            "duration_secs": 3600,
            "note": "test grant"
        })
        .to_string();
        let (status, resp) = post_json(state.clone(), "/api/v1/grants", &body, true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(v["ok"], true);
        assert!(v["id"].as_i64().unwrap() > 0);

        // 列表应包含刚创建的 grant
        let (status, resp) = get(state, "/api/v1/grants", true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        let list = v["data"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["controller_id"], "100000001");
        assert_eq!(list[0]["controlled_id"], "200000002");
    }

    #[tokio::test]
    async fn grants_create_without_auth_rejected() {
        let body = serde_json::json!({
            "controller_id": "a", "controlled_id": "b", "duration_secs": 60
        })
        .to_string();
        let (status, _) = post_json(test_state(), "/api/v1/grants", &body, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn grants_revoke_then_status_revoked() {
        let state = test_state();
        seed_controlled(&state, "200000002");
        let body = serde_json::json!({
            "controller_id": "100000001", "controlled_id": "200000002", "duration_secs": 60
        })
        .to_string();
        let (_, resp) = post_json(state.clone(), "/api/v1/grants", &body, true).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        let id = v["id"].as_i64().unwrap();

        // 撤销只接受 DELETE：GET 必须被拒绝（否则浏览器自动回发 Basic Auth → CSRF）
        let (status, _) = get(state.clone(), &format!("/api/v1/grants/{id}"), true).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        let (_, resp) = get(state.clone(), "/api/v1/grants", true).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(v["data"][0]["status"], "active", "GET 不应改变授权状态");

        let (status, _) = delete(state.clone(), &format!("/api/v1/grants/{id}"), true).await;
        assert_eq!(status, StatusCode::OK);

        let (_, resp) = get(state, "/api/v1/grants", true).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(v["data"][0]["revoked"], true);
        assert_eq!(v["data"][0]["status"], "revoked");
    }

    #[tokio::test]
    async fn audit_logs_grant_creation() {
        let state = test_state();
        seed_controlled(&state, "200000002");
        let body = serde_json::json!({
            "controller_id": "100000001", "controlled_id": "200000002", "duration_secs": 60
        })
        .to_string();
        post_json(state.clone(), "/api/v1/grants", &body, true).await;

        let (status, resp) = get(state, "/api/v1/audit", true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        let list = v["data"].as_array().unwrap();
        assert!(!list.is_empty());
        assert_eq!(list[0]["event"], "grant_create");
    }

    #[tokio::test]
    async fn packages_list_empty_dir() {
        let state = test_state();
        let (status, resp) = get(state, "/api/v1/packages", true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(v["ok"], true);
        assert!(v["data"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn package_download_blocks_path_traversal() {
        let state = test_state();
        let (status, _) = get(state, "/api/v1/packages/../etc/passwd", true).await;
        // 防目录穿越：返回 400（bad）或被路由规范化，总之不能泄露
        assert_ne!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn updater_manifest_missing_returns_404() {
        let (status, _) = get(test_state(), "/api/v1/updater/latest.json", false).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn updater_manifest_public_no_auth() {
        // 创建 manifest 文件，验证公开可访问
        let state = test_state();
        let path = std::path::Path::new(state.packages_dir.as_str()).join("updater-manifest.json");
        std::fs::write(&path, r#"{"version":"1.0.0"}"#).unwrap();

        let (status, body) = get(state, "/api/v1/updater/latest.json", false).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["version"], "1.0.0");
    }

    // ---------- 一键安装 / 公钥下发 ----------

    async fn create_token(state: &AppState) -> String {
        let body = serde_json::json!({"note": "test", "ttl_secs": 900}).to_string();
        let (status, resp) = post_json(state.clone(), "/api/v1/enroll-tokens", &body, true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        v["token"].as_str().unwrap().to_string()
    }

    fn keys_signed_path(sk: &ed25519_dalek::SigningKey, id: &str, ts: i64) -> String {
        use base64::Engine as _;
        use ed25519_dalek::Signer as _;
        let msg = format!("rebleach-agent-keys\n{id}\n{ts}");
        let sig =
            base64::engine::general_purpose::STANDARD.encode(sk.sign(msg.as_bytes()).to_bytes());
        format!(
            "/agent/ssh-keys?id={id}&ts={ts}&sig={}",
            percent_encode_path(&sig)
        )
    }

    #[tokio::test]
    async fn enroll_tokens_requires_auth() {
        let (status, _) = get(test_state(), "/api/v1/enroll-tokens", false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn enroll_token_single_use_allocates_device() {
        let state = test_state();
        let token = create_token(&state).await;
        let body = serde_json::json!({"token": token, "hostname": "pc-test"}).to_string();

        let (status, resp) = post_json(state.clone(), "/bootstrap/claim", &body, false).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        let id = v["device_id"].as_str().unwrap().to_string();
        assert_eq!(id.len(), 9);
        assert!(id.chars().all(|c| c.is_ascii_digit()));
        assert!(v["server"].as_str().unwrap().ends_with("/ws"));

        // 设备已入库，且角色为 controlled（授权创建的前置条件）
        let row: (String, String) = {
            let conn = state.db.lock();
            conn.query_row(
                "SELECT role, hostname FROM devices WHERE id=?1",
                rusqlite::params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(row.0, "controlled");
        assert_eq!(row.1, "pc-test");

        // 第二次使用同一令牌 → 410
        let (status, _) = post_json(state, "/bootstrap/claim", &body, false).await;
        assert_eq!(status, StatusCode::GONE);
    }

    #[tokio::test]
    async fn enroll_token_expired_returns_410() {
        let state = test_state();
        let token = "deadbeef".to_string();
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO enroll_tokens(token, note, created_at, expires_at, max_uses, used_count)
                 VALUES(?1,'expired',0,1,1,0)",
                rusqlite::params![token],
            )
            .unwrap();
        }
        let body = serde_json::json!({"token": token}).to_string();
        let (status, _) = post_json(state.clone(), "/bootstrap/claim", &body, false).await;
        assert_eq!(status, StatusCode::GONE);

        let (status, _) = get(
            state,
            &format!("/bootstrap/install.ps1?token={token}"),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::GONE);
    }

    #[tokio::test]
    async fn bootstrap_install_script_renders_server() {
        let state = test_state();
        let token = create_token(&state).await;
        let (status, body) = get(
            state,
            &format!("/bootstrap/install.ps1?token={token}"),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("__BASE__"));
        assert!(!text.contains("__TOKEN__"));
        assert!(text.contains(&token));
        assert!(text.contains("bootstrap/claim"));
    }

    #[tokio::test]
    async fn agent_ssh_keys_rejects_bad_signature() {
        use base64::Engine as _;
        let state = test_state();
        let sk = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let pk = base64::engine::general_purpose::STANDARD.encode(sk.verifying_key().to_bytes());
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO devices(id, role, pubkey, created_at, last_seen)
                 VALUES('200000002','controlled',?1,0,0)",
                rusqlite::params![pk],
            )
            .unwrap();
        }
        let now = now_epoch() as i64;

        // 签名错误
        let bad = format!(
            "/agent/ssh-keys?id=200000002&ts={now}&sig={}",
            percent_encode_path("AAAA")
        );
        let (status, _) = get(state.clone(), &bad, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // 时间戳漂移超过 300 秒
        let stale = keys_signed_path(&sk, "200000002", now - 1000);
        let (status, _) = get(state.clone(), &stale, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // 正确签名但无 grant → 公钥列表为空
        let ok = keys_signed_path(&sk, "200000002", now);
        let (status, resp) = get(state, &ok, false).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert!(v["keys"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn agent_ssh_keys_filtered_by_active_grant() {
        use base64::Engine as _;
        let state = test_state();
        let sk = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let pk = base64::engine::general_purpose::STANDARD.encode(sk.verifying_key().to_bytes());
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO devices(id, role, pubkey, created_at, last_seen)
                 VALUES('200000002','controlled',?1,0,0)",
                rusqlite::params![pk],
            )
            .unwrap();
        }
        // 登记主控端公钥
        let key_body = serde_json::json!({
            "controller_id": "100000001",
            "pubkey": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITESTKEY operator@test"
        })
        .to_string();
        let (status, _) = post_json(state.clone(), "/api/v1/ssh-keys", &key_body, true).await;
        assert_eq!(status, StatusCode::OK);

        // 无授权 → 空
        let now = now_epoch() as i64;
        let path = keys_signed_path(&sk, "200000002", now);
        let (_, resp) = get(state.clone(), &path, false).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert!(v["keys"].as_array().unwrap().is_empty());

        // 建授权 → 有值
        let grant = serde_json::json!({
            "controller_id": "100000001",
            "controlled_id": "200000002",
            "duration_secs": 3600
        })
        .to_string();
        let (status, resp) = post_json(state.clone(), "/api/v1/grants", &grant, true).await;
        assert_eq!(status, StatusCode::OK);
        let grant_id = serde_json::from_slice::<serde_json::Value>(&resp).unwrap()["id"]
            .as_i64()
            .unwrap();

        let (status, resp) = get(state.clone(), &path, false).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        let keys = v["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 1);
        assert!(keys[0]["pubkey"].as_str().unwrap().starts_with("ssh-ed25519 "));

        // 撤销授权 → 公钥立即消失
        let (status, _) = delete(state.clone(), &format!("/api/v1/grants/{grant_id}"), true).await;
        assert_eq!(status, StatusCode::OK);
        let (_, resp) = get(state, &path, false).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert!(v["keys"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ssh_keys_register_list_revoke() {
        let state = test_state();
        let body = serde_json::json!({
            "controller_id": "100000001",
            "pubkey": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOPERATORKEY a@b"
        })
        .to_string();
        let (status, resp) = post_json(state.clone(), "/api/v1/ssh-keys", &body, true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        let id = v["id"].as_i64().unwrap();
        assert_eq!(v["duplicated"], false);

        // 重复登记幂等
        let (_, resp) = post_json(state.clone(), "/api/v1/ssh-keys", &body, true).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(v["id"].as_i64().unwrap(), id);
        assert_eq!(v["duplicated"], true);

        let (status, resp) = get(state.clone(), "/api/v1/ssh-keys", true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(v["data"].as_array().unwrap().len(), 1);
        assert_eq!(v["data"][0]["comment"], "a@b");

        let (status, _) = delete(state.clone(), &format!("/api/v1/ssh-keys/{id}"), true).await;
        assert_eq!(status, StatusCode::OK);
        let (_, resp) = get(state, "/api/v1/ssh-keys", true).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(v["data"][0]["revoked"], true);
    }

    #[tokio::test]
    async fn ssh_keys_rejects_invalid_pubkey() {
        let state = test_state();
        let body = serde_json::json!({
            "controller_id": "100000001",
            "pubkey": "not-a-key\nssh-ed25519 AAAA x"
        })
        .to_string();
        let (status, _) = post_json(state, "/api/v1/ssh-keys", &body, true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn admin_access_page_requires_auth() {
        let state = test_state();
        let (status, _) = get(state.clone(), "/admin/access", false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = get(state, "/admin/access", true).await;
        assert_eq!(status, StatusCode::OK);
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("接入配置"));
        assert!(html.contains("/bootstrap/install.ps1"));
        assert!(html.contains("/api/v1/ssh-keys"));
    }

    #[tokio::test]
    async fn enroll_token_revoke_unused() {
        let state = test_state();
        let token = create_token(&state).await;
        let (status, _) = delete(
            state.clone(),
            &format!("/api/v1/enroll-tokens/{token}"),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // 作废后令牌不存在 → claim 404
        let body = serde_json::json!({"token": token}).to_string();
        let (status, _) = post_json(state, "/bootstrap/claim", &body, false).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn enroll_token_revoke_used_rejected() {
        let state = test_state();
        let token = create_token(&state).await;
        let body = serde_json::json!({"token": token}).to_string();
        let (status, _) = post_json(state.clone(), "/bootstrap/claim", &body, false).await;
        assert_eq!(status, StatusCode::OK);

        // 已使用的令牌不允许作废，记录保留
        let (status, _) = delete(
            state.clone(),
            &format!("/api/v1/enroll-tokens/{token}"),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (_, resp) = get(state, "/api/v1/enroll-tokens", true).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(v["data"].as_array().unwrap().len(), 1);
        assert_eq!(v["data"][0]["status"], "used");
    }

    // ============================================================
    // 本轮加固新增的测试
    // ============================================================

    /// 默认管理员口令必须拦在启动阶段
    #[test]
    fn default_admin_password_rejected() {
        assert!(check_admin_credentials("admin", "admin", false).is_err());
        assert!(check_admin_credentials("admin", "admin", true).is_ok());
        assert!(check_admin_credentials("admin", "s3cret-pass", false).is_ok());
    }

    /// 授权时长必须有上界，且不能溢出
    #[tokio::test]
    async fn grant_duration_overflow_rejected() {
        let state = test_state();
        seed_controlled(&state, "200000002");
        for body in [
            serde_json::json!({
                "controller_id": "100000001", "controlled_id": "200000002",
                "duration_unit": "nm", "duration_value": u64::MAX
            }),
            serde_json::json!({
                "controller_id": "100000001", "controlled_id": "200000002",
                "duration_unit": "d", "duration_value": 100000
            }),
        ] {
            let (status, resp) =
                post_json(state.clone(), "/api/v1/grants", &body.to_string(), true).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(String::from_utf8_lossy(&resp).contains("上限"));
        }
        // 合法时长仍可创建
        let body = serde_json::json!({
            "controller_id": "100000001", "controlled_id": "200000002",
            "duration_unit": "h", "duration_value": 2
        });
        let (status, _) = post_json(state, "/api/v1/grants", &body.to_string(), true).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// 心跳只写内存，flush_presence 才落库（批量提交）
    #[tokio::test]
    async fn presence_writes_are_batched() {
        let state = test_state();
        seed_controlled(&state, "200000002");
        touch_device(&state, &Some("200000002".to_string()), Some(true));
        touch_device(&state, &Some("200000002".to_string()), Some(false));

        let before = db_op(&state, |conn| {
            conn.query_row(
                "SELECT last_seen, busy FROM devices WHERE id='200000002'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
        })
        .await;
        assert_eq!(before, (0, 0), "心跳不应立刻写库");

        assert_eq!(flush_presence(&state).await, 1);
        let after = db_op(&state, |conn| {
            conn.query_row(
                "SELECT last_seen, busy FROM devices WHERE id='200000002'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
        })
        .await;
        assert!(after.0 > 0, "落库应刷新 last_seen");
        assert_eq!(after.1, 0, "落库应写入最新的 busy");
        // 队列已清空，再次 flush 不写任何行
        assert_eq!(flush_presence(&state).await, 0);
    }

    /// 高频拒绝事件（sdp_blocked）必须节流，避免被用来刷审计表
    #[tokio::test]
    async fn audit_high_frequency_events_throttled() {
        let state = test_state();
        for _ in 0..5 {
            audit(&state, "sdp_blocked", "100000001", "200000002", "window gone").await;
        }
        let rows = db_op(&state, |conn| {
            conn.query_row("SELECT COUNT(*) FROM audit", [], |r| r.get::<_, i64>(0))
                .unwrap()
        })
        .await;
        assert_eq!(rows, 1, "5s 窗口内同一 (event,actor,peer) 只应落一条");
        assert_eq!(
            state
                .rt
                .counters
                .audit_throttled
                .load(std::sync::atomic::Ordering::Relaxed),
            4
        );
        // 普通事件不受节流影响
        for _ in 0..3 {
            audit(&state, "register", "100000001", "", "role=controller").await;
        }
        let rows = db_op(&state, |conn| {
            conn.query_row("SELECT COUNT(*) FROM audit", [], |r| r.get::<_, i64>(0))
                .unwrap()
        })
        .await;
        assert_eq!(rows, 4);
    }

    /// 注册限速：窗口内超出配额即拒绝，窗口滚动后恢复
    #[test]
    fn register_rate_limit_works() {
        let state = test_state();
        let mut limits = test_limits();
        limits.register_per_min = 2;
        let state2 = AppState {
            rt: Arc::new(Runtime::new(limits)),
            ..state
        };
        assert!(register_allowed(&state2, "1.2.3.4"));
        assert!(register_allowed(&state2, "1.2.3.4"));
        assert!(!register_allowed(&state2, "1.2.3.4"), "第 3 次应被限速");
        assert!(register_allowed(&state2, "5.6.7.8"), "其它 IP 不受影响");
        // 把窗口推到 60s 之前，计数应重置
        {
            let mut map = state2.rt.reg_rate.lock();
            let e = map.get_mut("1.2.3.4").unwrap();
            e.0 = e.0.saturating_sub(120);
        }
        assert!(register_allowed(&state2, "1.2.3.4"));
    }

    /// /api/v1/status 暴露连接数、DB 健康与计数器，且需要鉴权
    #[tokio::test]
    async fn status_endpoint_reports_counters() {
        let state = test_state();
        let (status, _) = get(state.clone(), "/api/v1/status", false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = get(state, "/api/v1/status", true).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["data"]["db_ok"], true);
        assert_eq!(v["data"]["online_clients"], 0);
        assert!(v["data"]["counters"]["ws_accepted"].is_number());
    }

    // ---------- AI 审计接收端 ----------
    const AI_TOKEN: &str = "ai-test-token";

    async fn post_json_bearer(
        state: AppState,
        path: &str,
        body: &str,
        token: Option<&str>,
    ) -> (StatusCode, Vec<u8>) {
        let app = build_app(state);
        let mut req = Request::builder()
            .uri(path)
            .method("POST")
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = app
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes)
    }

    fn ai_event(seq: u64, prev: &str, hash: &str) -> serde_json::Value {
        serde_json::json!({
            "seq": seq,
            "ts": 1_760_000_000i64 + seq as i64,
            "prev_hash": prev,
            "hash": hash,
            "kind": "tool_call",
            "payload": {"tool": "screenshot", "ok": true},
        })
    }

    fn ai_count(state: &AppState) -> i64 {
        let conn = state.db.lock();
        conn.query_row("SELECT COUNT(*) FROM ai_audit", [], |r| r.get(0))
            .unwrap()
    }

    #[tokio::test]
    async fn ai_audit_requires_bearer_token() {
        let state = test_state();
        let h1 = "11".repeat(32);
        let body = serde_json::json!({
            "stream_id": "stream-1",
            "events": [ai_event(1, "", &h1)],
        })
        .to_string();

        let (s, resp) = post_json_bearer(state.clone(), "/api/v1/ai/audit", &body, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert!(!String::from_utf8_lossy(&resp).contains(AI_TOKEN));

        let (s, _) =
            post_json_bearer(state.clone(), "/api/v1/ai/audit", &body, Some("wrong")).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // 管理端 Basic Auth 不能替代 Bearer，也说明该路由未被 admin_middleware 包住
        let (s, _) = post_json(state.clone(), "/api/v1/ai/audit", &body, true).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // 未配置 token → 503
        let disabled = AppState {
            ai: Arc::new(AiAuditConfig {
                token: String::new(),
                max_batch: 8,
                max_body: 64 * 1024,
            }),
            ..state
        };
        let (s, _) = post_json_bearer(disabled, "/api/v1/ai/audit", &body, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn ai_audit_accepts_chain_and_is_idempotent() {
        let state = test_state();
        let h1 = "11".repeat(32);
        let h2 = "22".repeat(32);
        let batch = serde_json::json!({
            "stream_id": "stream-1",
            "events": [ai_event(1, "", &h1), ai_event(2, &h1, &h2)],
        })
        .to_string();

        let (s, body) = post_json_bearer(
            state.clone(),
            "/api/v1/ai/audit",
            &batch,
            Some(AI_TOKEN),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["accepted"], 2);
        assert_eq!(v["duplicates"], 0);
        assert_eq!(ai_count(&state), 2);

        // 重放整批：全部按重复忽略
        let (s, body) = post_json_bearer(
            state.clone(),
            "/api/v1/ai/audit",
            &batch,
            Some(AI_TOKEN),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["accepted"], 0);
        assert_eq!(v["duplicates"], 2);
        assert_eq!(ai_count(&state), 2);

        // 链信息落库正确
        let row: (String, String, String) = {
            let conn = state.db.lock();
            conn.query_row(
                "SELECT prev_hash, hash, kind FROM ai_audit WHERE stream_id='stream-1' AND seq=2",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap()
        };
        assert_eq!(row.0, h1);
        assert_eq!(row.1, h2);
        assert_eq!(row.2, "tool_call");
    }

    #[tokio::test]
    async fn ai_audit_rejects_broken_chain() {
        let state = test_state();
        let h1 = "aa".repeat(32);
        let h2 = "bb".repeat(32);
        let h3 = "cc".repeat(32);
        let first = serde_json::json!({
            "stream_id": "s", "events": [ai_event(1, "", &h1)],
        })
        .to_string();
        let (s, _) = post_json_bearer(state.clone(), "/api/v1/ai/audit", &first, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::OK);

        // prev_hash 与上一条 hash 不连续
        let broken = serde_json::json!({
            "stream_id": "s", "events": [ai_event(2, &h2, &h3)],
        })
        .to_string();
        let (s, _) =
            post_json_bearer(state.clone(), "/api/v1/ai/audit", &broken, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(ai_count(&state), 1, "整批回滚，不应部分写入");

        // 链首 prev_hash 非空且非全零
        let bad_first = serde_json::json!({
            "stream_id": "other", "events": [ai_event(1, &h1, &h2)],
        })
        .to_string();
        let (s, _) = post_json_bearer(
            state.clone(),
            "/api/v1/ai/audit",
            &bad_first,
            Some(AI_TOKEN),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

        // 全零 prev_hash 作为链首是允许的
        let zero = "0".repeat(64);
        let zero_first = serde_json::json!({
            "stream_id": "other", "events": [ai_event(1, &zero, &h2)],
        })
        .to_string();
        let (s, _) = post_json_bearer(state, "/api/v1/ai/audit", &zero_first, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn ai_audit_rejects_bad_seq_and_conflicts() {
        let state = test_state();
        let h1 = "01".repeat(32);
        let h2 = "02".repeat(32);
        let h3 = "03".repeat(32);
        let h4 = "04".repeat(32);

        // 批内重复 seq
        let dup_in_batch = serde_json::json!({
            "stream_id": "s", "events": [ai_event(2, "", &h1), ai_event(2, &h1, &h2)],
        })
        .to_string();
        let (s, _) = post_json_bearer(
            state.clone(),
            "/api/v1/ai/audit",
            &dup_in_batch,
            Some(AI_TOKEN),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(ai_count(&state), 0);

        // 批内倒序
        let reversed = serde_json::json!({
            "stream_id": "s", "events": [ai_event(5, "", &h1), ai_event(3, &h1, &h2)],
        })
        .to_string();
        let (s, _) =
            post_json_bearer(state.clone(), "/api/v1/ai/audit", &reversed, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

        // 先写入 seq=5，再提交更小的 seq=3 → 拒绝
        let first = serde_json::json!({
            "stream_id": "s", "events": [ai_event(5, "", &h1)],
        })
        .to_string();
        let (s, _) = post_json_bearer(state.clone(), "/api/v1/ai/audit", &first, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::OK);
        let older = serde_json::json!({
            "stream_id": "s", "events": [ai_event(3, &h1, &h2)],
        })
        .to_string();
        let (s, _) =
            post_json_bearer(state.clone(), "/api/v1/ai/audit", &older, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

        // 同 seq 不同 hash → 409（视为链被篡改）
        let tampered = serde_json::json!({
            "stream_id": "s", "events": [ai_event(5, "", &h4)],
        })
        .to_string();
        let (s, _) =
            post_json_bearer(state.clone(), "/api/v1/ai/audit", &tampered, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::CONFLICT);
        assert_eq!(ai_count(&state), 1);

        // 非法 hex
        let bad_hex = serde_json::json!({
            "stream_id": "s", "events": [ai_event(6, &h1, "not-hex")],
        })
        .to_string();
        let (s, _) = post_json_bearer(state, "/api/v1/ai/audit", &bad_hex, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let _ = h3;
    }

    #[tokio::test]
    async fn ai_audit_enforces_batch_and_body_limits() {
        let state = test_state();
        let mut events = Vec::new();
        for i in 0..9u64 {
            events.push(ai_event(i + 1, "", &format!("{:064x}", i)));
        }
        let too_many = serde_json::json!({"stream_id": "s", "events": events}).to_string();
        let (s, _) = post_json_bearer(
            state.clone(),
            "/api/v1/ai/audit",
            &too_many,
            Some(AI_TOKEN),
        )
        .await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "max_batch=8");

        // 请求体超过 64KB（测试态上限）→ 413
        let huge = serde_json::json!({
            "stream_id": "s",
            "events": [{
                "seq": 1, "ts": 1, "prev_hash": "", "hash": "ab".repeat(32),
                "kind": "tool_call", "payload": {"blob": "x".repeat(80 * 1024)},
            }],
        })
        .to_string();
        let (s, _) = post_json_bearer(state, "/api/v1/ai/audit", &huge, Some(AI_TOKEN)).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// 计数器应随入库/重复/拒绝累加，并出现在 /api/v1/status
    #[tokio::test]
    async fn ai_audit_counters_visible_in_status() {
        let state = test_state();
        let h1 = "0a".repeat(32);
        let batch = serde_json::json!({
            "stream_id": "s", "events": [ai_event(1, "", &h1)],
        })
        .to_string();
        post_json_bearer(state.clone(), "/api/v1/ai/audit", &batch, Some(AI_TOKEN)).await;
        post_json_bearer(state.clone(), "/api/v1/ai/audit", &batch, Some(AI_TOKEN)).await;
        post_json_bearer(state.clone(), "/api/v1/ai/audit", &batch, Some("bad")).await;

        let (s, body) = get(state, "/api/v1/status", true).await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["data"]["counters"]["ai_audit_accepted"], 1);
        assert_eq!(v["data"]["counters"]["ai_audit_duplicates"], 1);
        assert_eq!(v["data"]["counters"]["ai_audit_rejected"], 1);
    }

    // ---------- Phase 1：多租户 / Fleet / Token / Session 票据 / 分页 ----------

    /// 通用请求构造：method + 可选 body + 可选 Authorization 头
    async fn send(
        state: AppState,
        method: &str,
        path: &str,
        body: Option<&str>,
        auth: Option<&str>,
    ) -> (StatusCode, Vec<u8>) {
        let app = build_app(state);
        let mut req = Request::builder().uri(path).method(method);
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        let payload = body.map(|b| Body::from(b.to_string())).unwrap_or_else(Body::empty);
        let resp = app.oneshot(req.body(payload).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes)
    }

    fn bearer(t: &str) -> String {
        format!("Bearer {t}")
    }

    fn seed_device(state: &AppState, id: &str, tenant: &str, fleet: Option<i64>) {
        let conn = state.db.lock();
        conn.execute(
            "INSERT INTO devices(id, role, created_at, last_seen, tenant_id, fleet_id)
             VALUES(?1,'controlled',0,0,?2,?3)",
            rusqlite::params![id, tenant, fleet],
        )
        .unwrap();
    }

    /// 直接写库造 API token（等价于 POST /api/v1/tokens 返回的明文）
    fn seed_api_token(
        state: &AppState,
        id: &str,
        secret: &str,
        tenant: &str,
        role: &str,
        scopes: &str,
        expires_at: Option<i64>,
    ) -> String {
        let conn = state.db.lock();
        conn.execute(
            "INSERT INTO api_tokens(id, tenant_id, name, token_hash, role, scopes,
                created_at, expires_at, revoked)
             VALUES(?1,?2,'test',?3,?4,?5,?6,?7,0)",
            rusqlite::params![
                id,
                tenant,
                api_token_hash(id, secret),
                role,
                scopes,
                now_epoch() as i64,
                expires_at
            ],
        )
        .unwrap();
        format!("rbt_{id}_{secret}")
    }

    fn device_ids(body: &[u8]) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap();
        v["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn basic_auth_backward_compatible() {
        let state = test_state();
        // 旧 Basic 行为不变：读设备、读状态都放行
        let (s, _) = get(state.clone(), "/api/v1/devices", true).await;
        assert_eq!(s, StatusCode::OK);
        let (s, body) = get(state.clone(), "/api/v1/status", true).await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["data"]["db_ok"], true);
        // 管理端页面同样可用
        let (s, _) = get(state.clone(), "/admin/devices", true).await;
        assert_eq!(s, StatusCode::OK);
        // 错误口令 / 无凭据 → 401
        let bad = format!(
            "Basic {}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "admin:wrong")
        );
        let (s, _) = send(state.clone(), "GET", "/api/v1/devices", None, Some(&bad)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, _) = get(state, "/api/v1/devices", false).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn tenant_isolation_devices_and_audit() {
        let state = test_state();
        let (s, _) = post_json(
            state.clone(),
            "/api/v1/tenants",
            &serde_json::json!({"id": "t1", "name": "租户一"}).to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        seed_device(&state, "200000001", "t1", None);
        seed_device(&state, "200000002", "default", None);

        // default 管理员看不到 t1 的设备
        let (s, body) = get(state.clone(), "/api/v1/devices", true).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(device_ids(&body), vec!["200000002".to_string()]);

        // t1 的 token 只看得到 t1 的设备
        let tok = seed_api_token(
            &state,
            "tk0001",
            "secretsecretsecret1",
            "t1",
            "viewer",
            "devices:read",
            None,
        );
        let (s, body) = send(
            state.clone(),
            "GET",
            "/api/v1/devices",
            None,
            Some(&bearer(&tok)),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(device_ids(&body), vec!["200000001".to_string()]);

        // 跨租户读租户详情被拒
        let (s, _) = send(
            state.clone(),
            "GET",
            "/api/v1/tenants/default",
            None,
            Some(&bearer(&tok)),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // 审计按租户过滤
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO audit(ts, event, actor, peer, detail, tenant_id)
                 VALUES(0,'t1_only','x','','','t1')",
                [],
            )
            .unwrap();
        }
        let (_, body) = get(state.clone(), "/api/v1/audit", true).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let events: Vec<&str> = v["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect();
        assert!(!events.contains(&"t1_only"), "default 审计不应看到 t1 记录");
    }

    #[tokio::test]
    async fn token_scope_and_revocation_enforced() {
        let state = test_state();
        seed_controlled(&state, "200000002");
        let tok = seed_api_token(
            &state,
            "view1",
            "secretsecretsecret1",
            "default",
            "viewer",
            "devices:read",
            None,
        );
        let h = bearer(&tok);
        // viewer：可读设备
        let (s, _) = send(state.clone(), "GET", "/api/v1/devices", None, Some(&h)).await;
        assert_eq!(s, StatusCode::OK);
        // viewer：不能写授权
        let body = serde_json::json!({
            "controller_id": "100000001", "controlled_id": "200000002", "duration_secs": 60
        })
        .to_string();
        let (s, _) = send(state.clone(), "POST", "/api/v1/grants", Some(&body), Some(&h)).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        // viewer：不能管理 token
        let (s, _) = send(state.clone(), "GET", "/api/v1/tokens", None, Some(&h)).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        // 撤销后立刻失效（401）
        let (s, _) = delete(state.clone(), "/api/v1/tokens/view1", true).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = send(state.clone(), "GET", "/api/v1/devices", None, Some(&h)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn token_expired_rejected() {
        let state = test_state();
        let tok = seed_api_token(
            &state,
            "exp1",
            "secretsecretsecret1",
            "default",
            "admin",
            "admin",
            Some(now_epoch() as i64 - 1),
        );
        let (s, _) = send(state, "GET", "/api/v1/devices", None, Some(&bearer(&tok))).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn token_create_returns_plaintext_once() {
        let state = test_state();
        let (s, body) = post_json(
            state.clone(),
            "/api/v1/tokens",
            &serde_json::json!({"name": "ci", "role": "operator"}).to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let plain = v["token"].as_str().unwrap().to_string();
        assert!(plain.starts_with("rbt_"), "token 必须带 rbt_ 前缀");
        assert_eq!(v["role"], "operator");
        let (id, stored) = {
            let conn = state.db.lock();
            let id: String = conn
                .query_row("SELECT id FROM api_tokens LIMIT 1", [], |r| r.get(0))
                .unwrap();
            let hash: String = conn
                .query_row(
                    "SELECT token_hash FROM api_tokens WHERE id=?1",
                    rusqlite::params![&id],
                    |r| r.get(0),
                )
                .unwrap();
            (id, hash)
        };
        assert_ne!(stored, plain, "库内不得保存明文 token");
        assert_eq!(
            stored,
            sha256_hex(&plain.trim_start_matches("rbt_").replacen('_', ":", 1))
        );
        // 明文 token 可正常鉴权，列表里不出现 hash
        let (s, _) = send(
            state.clone(),
            "GET",
            "/api/v1/devices",
            None,
            Some(&bearer(&plain)),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (_, body) = get(state, "/api/v1/tokens", true).await;
        assert!(!String::from_utf8_lossy(&body).contains(&stored));
        assert!(id.len() >= 8);
    }

    #[tokio::test]
    async fn session_ticket_single_use_and_expiry() {
        let state = test_state();
        seed_controlled(&state, "200000002");
        let (s, body) = post_json(
            state.clone(),
            "/api/v1/sessions",
            &serde_json::json!({"device_id": "200000002"}).to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let sid = v["data"]["id"].as_str().unwrap().to_string();
        assert_eq!(v["data"]["state"], "active");

        let (s, body) = post_json(
            state.clone(),
            &format!("/api/v1/sessions/{sid}/ticket"),
            "{}",
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ttl_secs"], 30, "票据 TTL 固定 30 秒");
        assert_eq!(v["tenant_id"], "default");
        assert_eq!(v["subject"], "admin");
        let ticket = v["ticket"].as_str().unwrap().to_string();

        // 首次消费成功
        let first = {
            let conn = state.db.lock();
            consume_session_ticket(&conn, &ticket, &sid, "default", "admin")
        };
        assert!(first.is_ok());
        // 二次消费失败（一次性）
        let second = {
            let conn = state.db.lock();
            consume_session_ticket(&conn, &ticket, &sid, "default", "admin")
        };
        assert_eq!(second.err(), Some("consumed"));

        // 已过期票据
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO session_tickets(token_hash, session_id, tenant_id, device_id,
                    subject, created_at, expires_at)
                 VALUES(?1,?2,'default','200000002','admin',0,?3)",
                rusqlite::params![sha256_hex("expired-token"), sid, now_epoch() as i64 - 1],
            )
            .unwrap();
        }
        let expired = {
            let conn = state.db.lock();
            verify_session_ticket(&conn, "expired-token")
        };
        assert_eq!(expired.err(), Some("expired"));

        // 绑定校验：换租户/换 subject 都不通过
        let (_, body) = post_json(
            state.clone(),
            &format!("/api/v1/sessions/{sid}/ticket"),
            "{}",
            true,
        )
        .await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let t2 = v["ticket"].as_str().unwrap().to_string();
        let mismatched = {
            let conn = state.db.lock();
            consume_session_ticket(&conn, &t2, &sid, "other", "admin")
        };
        assert_eq!(mismatched.err(), Some("mismatched"));
    }

    #[tokio::test]
    async fn session_lifecycle_and_ended_ticket_rejected() {
        let state = test_state();
        seed_controlled(&state, "200000002");
        let (_, body) = post_json(
            state.clone(),
            "/api/v1/sessions",
            &serde_json::json!({"device_id": "200000002", "controller_id": "100000001"})
                .to_string(),
            true,
        )
        .await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let sid = v["data"]["id"].as_str().unwrap().to_string();

        let (s, body) = get(state.clone(), "/api/v1/sessions", true).await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["total"], 1);
        assert_eq!(v["data"][0]["id"], sid.as_str());

        let (s, _) = post_json(state.clone(), &format!("/api/v1/sessions/{sid}/end"), "{}", true).await;
        assert_eq!(s, StatusCode::OK);
        // 结束后不能再签发票据
        let (s, _) = post_json(
            state.clone(),
            &format!("/api/v1/sessions/{sid}/ticket"),
            "{}",
            true,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
        let (s, body) = get(state.clone(), &format!("/api/v1/sessions/{sid}"), true).await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["data"]["state"], "ended");
    }

    /// 票据契约：mode 可选（默认 view）、响应带 ws_url、非法 mode 拒绝
    #[tokio::test]
    async fn session_ticket_mode_and_ws_url() {
        let state = test_state();
        seed_controlled(&state, "200000003");
        let (s, body) = post_json(
            state.clone(),
            "/api/v1/sessions",
            &serde_json::json!({"device_id": "200000003"}).to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let sid = v["data"]["id"].as_str().unwrap().to_string();

        // 显式 record
        let (s, body) = post_json(
            state.clone(),
            &format!("/api/v1/sessions/{sid}/ticket"),
            r#"{"mode":"record"}"#,
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["mode"], "record");
        assert_eq!(v["ttl_secs"], 30);
        assert_eq!(v["session_id"], sid.as_str());
        let ws_url = v["ws_url"].as_str().unwrap();
        assert!(ws_url.ends_with("/ws"), "ws_url 应是可直接升级的地址：{ws_url}");
        assert!(ws_url.starts_with("ws://") || ws_url.starts_with("wss://"));

        // 空体（旧调用方）→ 默认 view
        let (s, body) = post_json(
            state.clone(),
            &format!("/api/v1/sessions/{sid}/ticket"),
            "",
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["mode"], "view");

        // 未知识别值
        let (s, _) = post_json(
            state.clone(),
            &format!("/api/v1/sessions/{sid}/ticket"),
            r#"{"mode":"control"}"#,
            true,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // /viewer 页面公开（票据即凭据），管理端仍需 Basic
        let (s, _) = get(state.clone(), "/viewer", false).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = get(state.clone(), "/admin/devices", false).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn fleet_crud_and_policy_inheritance() {
        let state = test_state();
        // 租户默认策略
        let (s, _) = send(
            state.clone(),
            "PATCH",
            "/api/v1/tenants/default",
            Some(&serde_json::json!({"policy": {"b": {"z": 0}, "c": 3}}).to_string()),
            Some(&basic_auth_header()),
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        let (s, body) = post_json(
            state.clone(),
            "/api/v1/fleets",
            &serde_json::json!({"name": "root", "policy": {"a": 1, "b": {"x": 1}}}).to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let root: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let root_id = root["id"].as_i64().unwrap();

        let (s, body) = post_json(
            state.clone(),
            "/api/v1/fleets",
            &serde_json::json!({"name": "child", "parent_id": root_id,
                "policy": {"b": {"y": 2}}})
            .to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let child: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let child_id = child["id"].as_i64().unwrap();

        // 继承：tenant → root → child 深合并
        let (s, body) = get(state.clone(), &format!("/api/v1/fleets/{child_id}/policy"), true).await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["policy"]["a"], 1);
        assert_eq!(v["policy"]["b"]["x"], 1);
        assert_eq!(v["policy"]["b"]["y"], 2);
        assert_eq!(v["policy"]["b"]["z"], 0);
        assert_eq!(v["policy"]["c"], 3);

        // 设备分配
        seed_device(&state, "200000003", "default", None);
        let (s, body) = post_json(
            state.clone(),
            &format!("/api/v1/fleets/{child_id}/devices"),
            &serde_json::json!({"device_ids": ["200000003", "299999999"]}).to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["assigned"], 1);
        assert_eq!(v["not_found"][0], "299999999");

        let (_, body) = get(state.clone(), "/api/v1/devices", true).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["data"][0]["fleet_id"], child_id);

        // 解除分配
        let (s, _) = delete(
            state.clone(),
            &format!("/api/v1/fleets/{child_id}/devices/200000003"),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        // 有子编队时不能删父编队
        let (s, _) = delete(state.clone(), &format!("/api/v1/fleets/{root_id}"), true).await;
        assert_eq!(s, StatusCode::CONFLICT);
        let (s, _) = delete(state.clone(), &format!("/api/v1/fleets/{child_id}"), true).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = delete(state.clone(), &format!("/api/v1/fleets/{root_id}"), true).await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn devices_pagination_and_total() {
        let state = test_state();
        for (i, id) in ["200000011", "200000012", "200000013", "200000014", "200000015"]
            .iter()
            .enumerate()
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO devices(id, role, created_at, last_seen, tenant_id)
                 VALUES(?1,'controlled',0,?2,'default')",
                rusqlite::params![id, i as i64 + 1],
            )
            .unwrap();
        }
        // 带参数：分页响应含 total/limit/offset
        let (s, body) = get(state.clone(), "/api/v1/devices?limit=2&offset=1", true).await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["total"], 5);
        assert_eq!(v["limit"], 2);
        assert_eq!(v["offset"], 1);
        assert_eq!(v["data"].as_array().unwrap().len(), 2);

        // 无参数：保持旧响应形状（没有 total 字段），且返回全量
        let (_, body) = get(state.clone(), "/api/v1/devices", true).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v.get("total").is_none());
        assert_eq!(v["data"].as_array().unwrap().len(), 5);

        // 超过上限被压到 500
        let (_, body) = get(state.clone(), "/api/v1/devices?limit=9999", true).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["limit"], 500);
    }

    #[tokio::test]
    async fn tenant_crud_and_delete_guard() {
        let state = test_state();
        let (s, _) = post_json(
            state.clone(),
            "/api/v1/tenants",
            &serde_json::json!({"id": "acme", "name": "Acme"}).to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        // 重复创建 409
        let (s, _) = post_json(
            state.clone(),
            "/api/v1/tenants",
            &serde_json::json!({"id": "acme", "name": "Acme"}).to_string(),
            true,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
        // PATCH 名称与策略
        let (s, body) = send(
            state.clone(),
            "PATCH",
            "/api/v1/tenants/acme",
            Some(&serde_json::json!({"name": "Acme 2", "policy": {"k": "v"}}).to_string()),
            Some(&basic_auth_header()),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["data"]["name"], "Acme 2");
        assert_eq!(v["data"]["policy"]["k"], "v");
        // default 不可删除
        let (s, _) = delete(state.clone(), "/api/v1/tenants/default", true).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        // 有设备时不可删
        seed_device(&state, "200000021", "acme", None);
        let (s, _) = delete(state.clone(), "/api/v1/tenants/acme", true).await;
        assert_eq!(s, StatusCode::CONFLICT);
        {
            let conn = state.db.lock();
            conn.execute("DELETE FROM devices WHERE tenant_id='acme'", []).unwrap();
        }
        let (s, _) = delete(state.clone(), "/api/v1/tenants/acme", true).await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn old_database_upgrades_in_place() {
        // 模拟 p0 版本的旧库：devices 没有 tenant_id/fleet_id，其它表也没有 tenant_id
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE devices (
                id TEXT PRIMARY KEY, role TEXT NOT NULL, pubkey TEXT, hostname TEXT,
                busy INTEGER NOT NULL DEFAULT 0, created_at INTEGER, last_seen INTEGER
            );
            CREATE TABLE grants (
                id INTEGER PRIMARY KEY AUTOINCREMENT, controller_id TEXT NOT NULL,
                controlled_id TEXT NOT NULL, start_at INTEGER NOT NULL, end_at INTEGER NOT NULL,
                revoked INTEGER NOT NULL DEFAULT 0, note TEXT, created_at INTEGER,
                CHECK (start_at < end_at)
            );
            CREATE TABLE audit (
                id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, event TEXT NOT NULL,
                actor TEXT, peer TEXT, detail TEXT
            );
            CREATE TABLE enroll_tokens (
                token TEXT PRIMARY KEY, note TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL, max_uses INTEGER NOT NULL DEFAULT 1,
                used_count INTEGER NOT NULL DEFAULT 0, used_at INTEGER, used_ip TEXT
            );
            CREATE TABLE ssh_keys (
                id INTEGER PRIMARY KEY AUTOINCREMENT, controller_id TEXT NOT NULL,
                pubkey TEXT NOT NULL, comment TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE ai_audit (
                stream_id TEXT NOT NULL, seq INTEGER NOT NULL, ts INTEGER NOT NULL,
                prev_hash TEXT NOT NULL, hash TEXT NOT NULL, kind TEXT NOT NULL,
                payload_json TEXT NOT NULL, received_at INTEGER NOT NULL,
                PRIMARY KEY(stream_id, seq)
            );
            INSERT INTO devices(id, role, created_at, last_seen)
                VALUES('200000099','controlled',1,2);
            INSERT INTO audit(ts, event) VALUES(1,'legacy_event');",
        )
        .unwrap();

        // 升级：新列补齐、default 租户落库、历史数据保留
        db_init(&conn).unwrap();
        let cols = table_columns(&conn, "devices");
        assert!(cols.contains("tenant_id") && cols.contains("fleet_id"));
        for t in ["grants", "audit", "enroll_tokens", "ssh_keys", "ai_audit"] {
            assert!(table_columns(&conn, t).contains("tenant_id"), "{t} 缺少 tenant_id");
        }
        let tenant: String = conn
            .query_row("SELECT tenant_id FROM devices WHERE id='200000099'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(tenant, DEFAULT_TENANT);
        let legacy_tenant: String = conn
            .query_row("SELECT tenant_id FROM audit WHERE event='legacy_event'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(legacy_tenant, DEFAULT_TENANT);
        let default_tenant: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tenants WHERE id=?1",
                rusqlite::params![DEFAULT_TENANT],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(default_tenant, 1);

        // 幂等：重复初始化不报错、不重复插租户
        db_init(&conn).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM tenants", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    // ---------- WebSocket 集成测试（真实 listener + tokio-tungstenite） ----------
    mod ws {
        use super::*;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as ClientMsg;

        type Client = tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >;

        async fn spawn(state: AppState) -> String {
            let app = build_app(state);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            format!("ws://{addr}/ws")
        }

        async fn connect(url: &str) -> Client {
            let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            ws
        }

        async fn send(ws: &mut Client, v: serde_json::Value) {
            ws.send(ClientMsg::Binary(v.to_string().into_bytes().into()))
                .await
                .unwrap();
        }

        /// 读一条服务端消息（JSON），超时/关闭返回 None
        async fn next_json(ws: &mut Client) -> Option<serde_json::Value> {
            loop {
                let msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
                    .await
                    .ok()??;
                match msg.ok()? {
                    ClientMsg::Binary(b) => return serde_json::from_slice(&b).ok(),
                    ClientMsg::Text(t) => return serde_json::from_str(&t).ok(),
                    ClientMsg::Close(_) => return None,
                    _ => continue,
                }
            }
        }

        #[tokio::test]
        async fn register_rejects_invalid_id() {
            let state = test_state();
            let url = spawn(state).await;
            let mut ws = connect(&url).await;
            send(
                &mut ws,
                serde_json::json!({"type":"register","id":"../bad id","role":"controlled","pubkey":"pk"}),
            )
            .await;
            let msg = next_json(&mut ws).await.expect("应收到错误");
            assert_eq!(msg["type"], "error");
            assert_eq!(msg["code"], "invalid_registration");

            // 超长 pubkey 同样拒绝
            let long = "A".repeat(300);
            send(
                &mut ws,
                serde_json::json!({"type":"register","id":"200000002","role":"controlled","pubkey":long}),
            )
            .await;
            let msg = next_json(&mut ws).await.expect("应收到错误");
            assert_eq!(msg["code"], "invalid_registration");
        }

        #[tokio::test]
        async fn connect_without_register_is_rejected() {
            let state = test_state();
            let url = spawn(state).await;
            let mut ws = connect(&url).await;
            send(&mut ws, serde_json::json!({"type":"connect","target":"200000002"})).await;
            let msg = next_json(&mut ws).await.expect("应收到错误");
            assert_eq!(msg["code"], "not_registered");
        }

        #[tokio::test]
        async fn register_persists_device_and_audit() {
            let state = test_state();
            let url = spawn(state.clone()).await;
            let mut ws = connect(&url).await;
            send(
                &mut ws,
                serde_json::json!({
                    "type":"register","id":"200000002","role":"controlled","pubkey":"pubkey-a",
                    "hostname":"pc-test"
                }),
            )
            .await;
            // 等待落库（注册是异步写库，这里轮询 DB）
            let mut ok = false;
            for _ in 0..50 {
                let row: Option<String> = db_op(&state, |conn| {
                    conn.query_row(
                        "SELECT hostname FROM devices WHERE id='200000002'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                })
                .await;
                if row.as_deref() == Some("pc-test") {
                    ok = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(ok, "设备应已注册入库");
            assert!(state.clients.read().contains_key("200000002"));
        }

        /// SessionEnd 无有效授权时必须被丢弃（防定向打断会话）
        #[tokio::test]
        async fn session_end_without_grant_blocked() {
            let state = test_state();
            let url = spawn(state.clone()).await;
            let mut attacker = connect(&url).await;
            send(
                &mut attacker,
                serde_json::json!({"type":"register","id":"100000001","role":"controller","pubkey":"k1"}),
            )
            .await;
            send(
                &mut attacker,
                serde_json::json!({"type":"session_end","peer":"200000002","reason":"x"}),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                state
                    .rt
                    .counters
                    .session_end_blocked
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            let rows = db_op(&state, |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM audit WHERE event='session_end'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
            })
            .await;
            assert_eq!(rows, 0, "被拒绝的 SessionEnd 不应写审计");
        }

        /// 用 Authorization: Bearer <ticket> 升级（浏览器走 ?ticket=，这里覆盖头部路径）。
        /// 票据被拒时握手返回 401/409，client_async 直接 Err。
        async fn connect_ticket(url: &str, ticket: &str) -> Option<Client> {
            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            let addr = url.trim_start_matches("ws://").trim_end_matches("/ws");
            let stream = tokio::net::TcpStream::connect(addr).await.ok()?;
            let mut req = url.into_client_request().ok()?;
            req.headers_mut()
                .insert("authorization", format!("Bearer {ticket}").parse().ok()?);
            tokio_tungstenite::client_async(
                req,
                tokio_tungstenite::MaybeTlsStream::Plain(stream),
            )
            .await
            .ok()
            .map(|(ws, _)| ws)
        }

        /// 构造一条 RBF1 媒体帧（payload 任意，服务端不解析编码）
        fn media_frame(kind: u8, flags: u8, seq: u32, f1: u16, f2: u16, payload: &[u8]) -> Vec<u8> {
            let mut v = Vec::with_capacity(MEDIA_HEADER_LEN + payload.len());
            v.extend_from_slice(b"RBF1");
            v.push(kind);
            v.push(flags);
            v.extend_from_slice(&seq.to_be_bytes());
            v.extend_from_slice(&0u64.to_be_bytes());
            v.extend_from_slice(&f1.to_be_bytes());
            v.extend_from_slice(&f2.to_be_bytes());
            v.extend_from_slice(payload);
            v
        }

        /// 起服务 + 注册被控端 + 建会话 + 签发票据，返回 (url, ticket, session_id)
        async fn setup_viewer(state: &AppState, device: &str, mode: &str) -> (String, String, String) {
            {
                let conn = state.db.lock();
                conn.execute(
                    "INSERT OR IGNORE INTO devices(id, role, created_at, last_seen)
                     VALUES(?1,'controlled',0,0)",
                    rusqlite::params![device],
                )
                .unwrap();
            }
            let (s, body) = post_json(
                state.clone(),
                "/api/v1/sessions",
                &serde_json::json!({"device_id": device}).to_string(),
                true,
            )
            .await;
            assert_eq!(s, StatusCode::OK);
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let sid = v["data"]["id"].as_str().unwrap().to_string();
            let (s, body) = post_json(
                state.clone(),
                &format!("/api/v1/sessions/{sid}/ticket"),
                &format!("{{\"mode\":\"{mode}\"}}"),
                true,
            )
            .await;
            assert_eq!(s, StatusCode::OK);
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let ticket = v["ticket"].as_str().unwrap().to_string();
            let url = spawn(state.clone()).await;
            (url, ticket, sid)
        }

        /// 票据 → viewer 注册 → 只读白名单 → 媒体/控制下行 → 一次性
        #[tokio::test]
        async fn viewer_ticket_registers_and_rejects_input() {
            let state = test_state();
            let (url, ticket, sid) = setup_viewer(&state, "200000002", "view").await;

            // 被控端先上线（viewer 接入要求设备在线）
            let mut agent = connect(&url).await;
            send(
                &mut agent,
                serde_json::json!({"type":"register","id":"200000002","role":"controlled","pubkey":"pk-agent"}),
            )
            .await;
            for _ in 0..100 {
                if state.clients.read().contains_key("200000002") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(state.clients.read().contains_key("200000002"));

            let mut viewer = connect_ticket(&url, &ticket).await.expect("票据应可升级");
            let ack = next_json(&mut viewer).await.expect("viewer 应收到回执");
            assert_eq!(ack["type"], "viewer_joined");
            assert_eq!(ack["mode"], "view");
            assert_eq!(ack["agent_online"], true);
            assert_eq!(ack["session_id"], sid.as_str());

            // Agent 侧收到 Incoming，且 viewer 标记为 true
            let inc = next_json(&mut agent).await.expect("agent 应收到 viewer 加入通知");
            assert_eq!(inc["type"], "incoming");
            assert_eq!(inc["viewer"], true);
            let vid = inc["from"].as_str().unwrap().to_string();

            // 越权 input 被转发层拒绝；合法 ping 才转发
            for bad in [
                r#"{"t":"mouse_move","x":1,"y":2}"#,
                r#"{"t":"key_down","k":"a"}"#,
                r#"{"t":"clipboard","text":"x"}"#,
            ] {
                viewer
                    .send(ClientMsg::Text(bad.into()))
                    .await
                    .unwrap();
            }
            viewer
                .send(ClientMsg::Text(r#"{"t":"ping","t_ms":7}"#.into()))
                .await
                .unwrap();
            let fwd = next_json(&mut agent).await.expect("ping 应转发给 agent");
            assert_eq!(fwd["type"], "viewer_control");
            assert_eq!(fwd["viewer"], vid.as_str());
            assert_eq!(fwd["session_id"], sid.as_str());
            assert!(fwd["payload"].as_str().unwrap().contains("\"ping\""));
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                state
                    .rt
                    .counters
                    .viewer_messages_blocked
                    .load(Ordering::Relaxed),
                3,
                "三条越权消息都应被拒绝"
            );

            // Agent → viewer：白名单内控制消息
            send(
                &mut agent,
                serde_json::json!({
                    "type":"viewer_payload",
                    "payload":"{\"t\":\"stats\",\"fps\":30,\"kbps\":1500,\"buffered\":0}"
                }),
            )
            .await;
            let stats = next_json(&mut viewer).await.expect("viewer 应收到 stats");
            assert_eq!(stats["t"], "stats");

            // Agent → viewer：白名单外的控制消息应被丢弃（不会到达 viewer）
            send(
                &mut agent,
                serde_json::json!({
                    "type":"viewer_payload",
                    "payload":"{\"t\":\"clipboard\",\"text\":\"secret\"}"
                }),
            )
            .await;

            // Agent → viewer：媒体帧二进制透传
            agent
                .send(ClientMsg::Binary(
                    media_frame(0, 1, 1, 640, 360, &[0, 0, 0, 1, 0x67]).into(),
                ))
                .await
                .unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(3), viewer.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            match frame {
                ClientMsg::Binary(b) => {
                    assert!(b.starts_with(b"RBF1"));
                    assert_eq!(b.len(), MEDIA_HEADER_LEN + 5);
                }
                other => panic!("应收到二进制媒体帧，实际 {other:?}"),
            }
            assert_eq!(
                state
                    .rt
                    .counters
                    .media_frames_forwarded
                    .load(Ordering::Relaxed),
                1
            );

            // 票据一次性：第二次升级必须失败
            assert!(
                connect_ticket(&url, &ticket).await.is_none(),
                "票据只能消费一次"
            );

            // 断开后注册表清理
            drop(viewer);
            for _ in 0..100 {
                let empty = state
                    .viewers
                    .read()
                    .get("200000002")
                    .map(|m| m.is_empty())
                    .unwrap_or(true);
                if empty {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                state
                    .viewers
                    .read()
                    .get("200000002")
                    .map(|m| m.is_empty())
                    .unwrap_or(true),
                "viewer 断开后注册表应清理"
            );
        }

        /// 已被拒绝的票据：会话已结束 / 租户被改绑 / 被控端离线
        #[tokio::test]
        async fn viewer_ticket_rejected_cases() {
            let state = test_state();
            let (url, ticket, sid) = setup_viewer(&state, "200000004", "view").await;
            let mut agent = connect(&url).await;
            send(
                &mut agent,
                serde_json::json!({"type":"register","id":"200000004","role":"controlled","pubkey":"pk"}),
            )
            .await;
            for _ in 0..100 {
                if state.clients.read().contains_key("200000004") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // 会话结束后票据作废
            let (s, _) = post_json(
                state.clone(),
                &format!("/api/v1/sessions/{sid}/end"),
                "{}",
                true,
            )
            .await;
            assert_eq!(s, StatusCode::OK);
            assert!(
                connect_ticket(&url, &ticket).await.is_none(),
                "已结束会话的票据必须拒绝"
            );
            assert_eq!(
                state
                    .rt
                    .counters
                    .viewer_ticket_rejected
                    .load(Ordering::Relaxed),
                1
            );

            // 票据绑定被篡改（tenant 与 session 不一致）
            let (_, ticket2, _) = setup_viewer(&state, "200000004", "record").await;
            {
                let conn = state.db.lock();
                conn.execute(
                    "UPDATE session_tickets SET tenant_id='other' WHERE token_hash=?1",
                    rusqlite::params![sha256_hex(&ticket2)],
                )
                .unwrap();
            }
            assert!(
                connect_ticket(&url, &ticket2).await.is_none(),
                "tenant 与 session 不一致必须拒绝"
            );
            assert_eq!(
                state
                    .rt
                    .counters
                    .viewer_ticket_rejected
                    .load(Ordering::Relaxed),
                2
            );

            // 被控端离线：票据不消费，直接 409
            let (_, ticket3, _) = setup_viewer(&state, "200000005", "view").await;
            assert!(
                connect_ticket(&url, &ticket3).await.is_none(),
                "设备离线时必须拒绝"
            );
            assert_eq!(
                state
                    .rt
                    .counters
                    .viewer_ticket_rejected
                    .load(Ordering::Relaxed),
                3
            );
            // 离线场景不消费票据：设备上线后同一票据仍可用（30s 内）
            let mut agent5 = connect(&url).await;
            send(
                &mut agent5,
                serde_json::json!({"type":"register","id":"200000005","role":"controlled","pubkey":"pk5"}),
            )
            .await;
            for _ in 0..100 {
                if state.clients.read().contains_key("200000005") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                connect_ticket(&url, &ticket3).await.is_some(),
                "设备上线后票据应仍可用"
            );
        }

        /// 超过 ws_max_frame 的帧应导致连接被关闭
        #[tokio::test]
        async fn oversized_frame_closes_connection() {
            let state = test_state();
            let url = spawn(state).await;
            let mut ws = connect(&url).await;
            let big = serde_json::json!({
                "type":"register","id":"200000002","role":"controlled","pubkey":"pk",
                "hostname":"x".repeat(400 * 1024)
            });
            let _ = ws
                .send(ClientMsg::Binary(big.to_string().into_bytes().into()))
                .await;
            // 服务端应断开：读到 Close 或 None/Err 都算通过
            let closed = loop {
                match tokio::time::timeout(Duration::from_secs(3), ws.next()).await {
                    Ok(Some(Ok(ClientMsg::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => break true,
                    Ok(Some(Ok(_))) => continue,
                    Err(_) => break false,
                }
            };
            assert!(closed, "超大帧应导致连接关闭");
        }

        /// 连接数上限：占满后新的握手返回 503
        #[tokio::test]
        async fn connection_limit_enforced() {
            let state = test_state();
            let mut limits = test_limits();
            limits.max_clients = 1;
            let state = AppState {
                rt: Arc::new(Runtime::new(limits)),
                ..state
            };
            let url = spawn(state.clone()).await;
            let _first = connect(&url).await;
            // 第一个连接已占位；第二个应被拒
            let resp = reqwest_like_get(&url).await;
            assert_eq!(resp, StatusCode::SERVICE_UNAVAILABLE);
        }

        /// 用极简的手写 HTTP 握手判断 Upgrade 是否被拒（避免额外依赖）
        async fn reqwest_like_get(ws_url: &str) -> StatusCode {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let addr = ws_url.trim_start_matches("ws://").trim_end_matches("/ws");
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = vec![0u8; 256];
            let n = stream.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let code = head
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse::<u16>().ok())
                .unwrap_or(0);
            StatusCode::from_u16(code).unwrap()
        }
    }
}
