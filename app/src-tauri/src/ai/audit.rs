//! AI 审计管线。
//!
//! 本地保持现有 `agent-audit.jsonl` 落盘，同时增加：
//! - 序号 + `prev_hash` + `hash` 的防篡改链；
//! - 批量集中上送（`REBLEACH_AI_AUDIT_URL` + `REBLEACH_AI_AUDIT_TOKEN`）；
//! - 可注入的 `AuditSink`，便于测试和后续接服务端 `ai_audit` 表。
//!
//! 上送契约（服务端实现不在本仓库范围内）：
//! `POST /api/v1/ai/audit`，`Authorization: Bearer <token>`，body 形如
//! `{"stream_id":"...","events":[{"seq":1,"ts":1700000000000,"prev_hash":"..","hash":"..","kind":"tool_call","payload":{...}}]}`。
//! 上送失败按退避重试；后台线程独立，不阻塞 Agent 主循环；token 只进请求头，不写日志。

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const MAX_AUDIT_BYTES: u64 = 8 * 1024 * 1024;

/// 服务端审计接收端点（相对 base URL）。
pub const AUDIT_ENDPOINT: &str = "/api/v1/ai/audit";

pub trait AuditSink: Send + Sync {
    fn record(&self, event: &Value);
}

/// 负责生成 hash-chain，然后把同一条已封链事件分发给本地/远端 sink。
pub struct AuditPipeline {
    state: Mutex<ChainState>,
    sinks: Vec<Arc<dyn AuditSink>>,
}

#[derive(Debug, Clone)]
struct ChainState {
    seq: u64,
    prev_hash: String,
}

impl AuditPipeline {
    pub fn new(seq: u64, prev_hash: impl Into<String>) -> Self {
        Self {
            state: Mutex::new(ChainState {
                seq,
                prev_hash: prev_hash.into(),
            }),
            sinks: Vec::new(),
        }
    }

    pub fn with_sink(mut self, sink: Arc<dyn AuditSink>) -> Self {
        self.sinks.push(sink);
        self
    }

    pub fn from_env() -> Self {
        let path = crate::ctlcfg::config_dir()
            .ok()
            .map(|dir| dir.join("agent-audit.jsonl"));
        let (seq, prev_hash) = path
            .as_deref()
            .map(last_chain_state)
            .unwrap_or((0, String::new()));
        let mut pipeline = Self::new(seq, prev_hash);
        if let Some(path) = path {
            pipeline = pipeline.with_sink(Arc::new(JsonlSink::new(path)));
        }
        if let Some(http) = BatchSink::from_env() {
            pipeline = pipeline.with_sink(Arc::new(http));
        }
        pipeline
    }

    pub fn hash_of(prev_hash: &str, event: &Value) -> String {
        let mut hasher = Sha256::new();
        hasher.update(prev_hash.as_bytes());
        hasher.update(serde_json::to_vec(event).unwrap_or_default());
        let digest = hasher.finalize();
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl AuditSink for AuditPipeline {
    fn record(&self, event: &Value) {
        let mut state = self.state.lock();
        state.seq = state.seq.saturating_add(1);
        let mut sealed = match event {
            Value::Object(map) => Value::Object(map.clone()),
            other => {
                let mut map = Map::new();
                map.insert("event".into(), other.clone());
                Value::Object(map)
            }
        };
        if let Some(map) = sealed.as_object_mut() {
            map.remove("hash");
            map.insert("seq".into(), json!(state.seq));
            map.insert("prev_hash".into(), json!(state.prev_hash));
        }
        let hash = Self::hash_of(&state.prev_hash, &sealed);
        if let Some(map) = sealed.as_object_mut() {
            map.insert("hash".into(), json!(hash));
        }
        state.prev_hash = hash;
        drop(state);

        for sink in &self.sinks {
            sink.record(&sealed);
        }
    }
}

/// 现有 JSONL 落盘的替代实现，增加轮转；事件由 `AuditPipeline` 封链。
pub struct JsonlSink {
    path: PathBuf,
}

impl JsonlSink {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn rotate_if_needed(&self) {
        let too_large = fs::metadata(&self.path)
            .map(|meta| meta.len() > MAX_AUDIT_BYTES)
            .unwrap_or(false);
        if too_large {
            let rotated = self.path.with_extension("jsonl.1");
            let _ = fs::rename(&self.path, rotated);
        }
    }
}

impl AuditSink for JsonlSink {
    fn record(&self, event: &Value) {
        self.rotate_if_needed();
        if let Some(parent) = self.path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let Ok(line) = serde_json::to_string(event) else {
            return;
        };
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// 测试/内存 sink，也方便后续接 IPC。
#[derive(Default)]
pub struct MemoryAuditSink {
    events: Mutex<Vec<Value>>,
}

impl MemoryAuditSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<Value> {
        self.events.lock().clone()
    }

    pub fn len(&self) -> usize {
        self.events.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl AuditSink for MemoryAuditSink {
    fn record(&self, event: &Value) {
        self.events.lock().push(event.clone());
    }
}

/// 一次 HTTP 上送。抽成 trait 以便测试不联网。
pub trait AuditTransport: Send + Sync {
    fn send(&self, body: &Value) -> Result<(), String>;
}

/// 真实 HTTP 传输：只保留 base URL 与 token，token 不参与日志输出。
pub struct HttpTransport {
    endpoint: String,
    token: Option<String>,
    client: reqwest::blocking::Client,
}

impl HttpTransport {
    pub fn new(raw_url: &str, token: Option<String>) -> Option<Self> {
        let endpoint = normalize_endpoint(raw_url)?;
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .ok()?;
        Some(Self {
            endpoint,
            token,
            client,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

impl AuditTransport for HttpTransport {
    fn send(&self, body: &Value) -> Result<(), String> {
        let mut request = self.client.post(&self.endpoint).json(body);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .map_err(|e| format!("审计上送请求失败：{e}"))?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("审计上送被拒绝：HTTP {}", status.as_u16()))
        }
    }
}

/// 把 base URL 规范成最终端点；已带路径的配置保持原样。
pub fn normalize_endpoint(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.ends_with(AUDIT_ENDPOINT) {
        Some(trimmed.to_string())
    } else {
        Some(format!("{trimmed}{AUDIT_ENDPOINT}"))
    }
}

#[derive(Debug, Clone)]
pub struct BatchOptions {
    /// 攒够多少条立即上送。
    pub max_batch: usize,
    /// 最长等待多久强制上送一批（毫秒）。
    pub flush_interval: Duration,
    /// 每次尝试前的等待时间；长度即为最大尝试次数。
    pub backoff: Vec<Duration>,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            max_batch: 20,
            flush_interval: Duration::from_secs(1),
            backoff: vec![
                Duration::ZERO,
                Duration::from_millis(500),
                Duration::from_secs(2),
                Duration::from_secs(5),
            ],
        }
    }
}

/// 批量上送 sink。`record` 只做入队，网络全部在后台线程完成。
pub struct BatchSink {
    tx: Sender<Value>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl BatchSink {
    pub fn new(transport: Arc<dyn AuditTransport>, stream_id: impl Into<String>) -> Self {
        Self::with_options(transport, stream_id, BatchOptions::default())
    }

    pub fn with_options(
        transport: Arc<dyn AuditTransport>,
        stream_id: impl Into<String>,
        options: BatchOptions,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<Value>();
        let stream_id = stream_id.into();
        let handle = thread::Builder::new()
            .name("rebleach-ai-audit".into())
            .spawn(move || worker(rx, transport, stream_id, options))
            .ok();
        Self {
            tx,
            handle: Mutex::new(handle),
        }
    }

    pub fn from_env() -> Option<Self> {
        let url = std::env::var("REBLEACH_AI_AUDIT_URL").ok()?;
        let token = std::env::var("REBLEACH_AI_AUDIT_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        let transport = HttpTransport::new(&url, token)?;
        Some(Self::new(Arc::new(transport), stream_id()))
    }

    /// 停止接收新事件，等待后台把剩余事件送完。测试与优雅退出使用。
    pub fn shutdown(self) {
        drop(self.tx);
        let handle = self.handle.lock().take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl AuditSink for BatchSink {
    fn record(&self, event: &Value) {
        // 通道满时丢弃而不是阻塞 Agent；本地 JSONL 仍保留完整记录。
        let _ = self.tx.send(event.clone());
    }
}

fn worker(
    rx: Receiver<Value>,
    transport: Arc<dyn AuditTransport>,
    stream_id: String,
    options: BatchOptions,
) {
    let mut batch: Vec<Value> = Vec::with_capacity(options.max_batch.max(1));
    loop {
        match rx.recv_timeout(options.flush_interval) {
            Ok(event) => {
                batch.push(wire_event(&event));
                if batch.len() >= options.max_batch.max(1) {
                    flush(&transport, &stream_id, &mut batch, &options);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if !batch.is_empty() {
                    flush(&transport, &stream_id, &mut batch, &options);
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                if !batch.is_empty() {
                    flush(&transport, &stream_id, &mut batch, &options);
                }
                return;
            }
        }
    }
}

fn flush(
    transport: &Arc<dyn AuditTransport>,
    stream_id: &str,
    batch: &mut Vec<Value>,
    options: &BatchOptions,
) {
    if batch.is_empty() {
        return;
    }
    let body = json!({
        "stream_id": stream_id,
        "events": std::mem::take(batch),
    });
    let attempts = options.backoff.len().max(1);
    for attempt in 0..attempts {
        if let Some(delay) = options.backoff.get(attempt)
            && !delay.is_zero()
        {
            thread::sleep(*delay);
        }
        if transport.send(&body).is_ok() {
            return;
        }
    }
    // 重试耗尽：丢弃这一批。本地 JSONL 已经落盘，可在服务端恢复后补采。
}

/// 与服务端约定的单条事件形态（字段名固定，便于服务端建表/校验链）。
fn wire_event(event: &Value) -> Value {
    json!({
        "seq": event.get("seq").and_then(Value::as_u64).unwrap_or(0),
        "ts": event.get("ts").and_then(Value::as_i64).unwrap_or(0),
        "prev_hash": event.get("prev_hash").and_then(Value::as_str).unwrap_or_default(),
        "hash": event.get("hash").and_then(Value::as_str).unwrap_or_default(),
        "kind": event.get("kind").and_then(Value::as_str).unwrap_or("event"),
        "payload": event.get("data").cloned().unwrap_or(Value::Null),
    })
}

/// 审计流标识：同一安装保持稳定，便于服务端按流校验 hash-chain。
fn stream_id() -> String {
    if let Ok(id) = std::env::var("REBLEACH_AI_AUDIT_STREAM") {
        let id = id.trim();
        if !id.is_empty() {
            return id.to_string();
        }
    }
    if let Ok(dir) = crate::ctlcfg::config_dir() {
        let path = dir.join("agent-audit-stream");
        if let Ok(existing) = fs::read_to_string(&path) {
            let existing = existing.trim();
            if existing.len() >= 8 {
                return existing.to_string();
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let _ = fs::write(&path, &id);
        return id;
    }
    uuid::Uuid::new_v4().to_string()
}

/// 无配置时的空 sink，保证调用方不需要 Option 分支。
pub struct NullSink;

impl AuditSink for NullSink {
    fn record(&self, _event: &Value) {}
}

pub fn default_sink() -> Arc<dyn AuditSink> {
    Arc::new(AuditPipeline::from_env())
}

fn last_chain_state(path: &Path) -> (u64, String) {
    let Ok(file) = fs::File::open(path) else {
        return (0, String::new());
    };
    let mut last: Option<Value> = None;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&line) {
            last = Some(value);
        }
    }
    let Some(last) = last else {
        return (0, String::new());
    };
    let seq = last.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let hash = last
        .get("hash")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    (seq, hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct TestTransport {
        sent: Mutex<Vec<Value>>,
        attempts: AtomicUsize,
        failures: AtomicUsize,
    }

    impl TestTransport {
        fn failing(times: usize) -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                attempts: AtomicUsize::new(0),
                failures: AtomicUsize::new(times),
            }
        }
    }

    impl AuditTransport for TestTransport {
        fn send(&self, body: &Value) -> Result<(), String> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let remaining = self.failures.load(Ordering::SeqCst);
            if remaining > 0 {
                self.failures.store(remaining - 1, Ordering::SeqCst);
                return Err("模拟失败".into());
            }
            self.sent.lock().push(body.clone());
            Ok(())
        }
    }

    fn fast_options(max_batch: usize) -> BatchOptions {
        BatchOptions {
            max_batch,
            flush_interval: Duration::from_millis(30),
            backoff: vec![Duration::ZERO, Duration::ZERO, Duration::ZERO],
        }
    }

    #[test]
    fn batch_body_matches_server_contract() {
        let transport = Arc::new(TestTransport::default());
        let sink = BatchSink::with_options(transport.clone(), "stream-1", fast_options(10));
        sink.record(&json!({
            "seq": 7,
            "ts": 1_700_000_000_123i64,
            "prev_hash": "aa",
            "hash": "bb",
            "kind": "tool_call",
            "data": { "tool": "rb_click" },
        }));
        sink.shutdown();

        let sent = transport.sent.lock();
        assert_eq!(sent.len(), 1);
        let body = &sent[0];
        assert_eq!(body["stream_id"], "stream-1");
        let events = body["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event["seq"], 7);
        assert_eq!(event["ts"], 1_700_000_000_123i64);
        assert_eq!(event["prev_hash"], "aa");
        assert_eq!(event["hash"], "bb");
        assert_eq!(event["kind"], "tool_call");
        assert_eq!(event["payload"]["tool"], "rb_click");
        assert!(event.get("data").is_none());
    }

    #[test]
    fn batching_groups_events_and_flushes_on_close() {
        let transport = Arc::new(TestTransport::default());
        let sink = BatchSink::with_options(
            transport.clone(),
            "stream-2",
            BatchOptions {
                max_batch: 50,
                flush_interval: Duration::from_millis(20),
                backoff: vec![Duration::ZERO],
            },
        );
        for seq in 1..=3 {
            sink.record(&json!({ "seq": seq, "ts": seq, "prev_hash": "p", "hash": "h", "kind": "k", "data": {} }));
        }
        sink.shutdown();

        let sent = transport.sent.lock();
        assert_eq!(sent.len(), 1, "关闭时应一次性冲掉剩余事件");
        assert_eq!(sent[0]["events"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn retries_with_backoff_until_success() {
        let transport = Arc::new(TestTransport::failing(2));
        let sink = BatchSink::with_options(transport.clone(), "stream-3", fast_options(1));
        sink.record(&json!({ "seq": 1, "ts": 1, "prev_hash": "", "hash": "h", "kind": "k", "data": {} }));
        sink.shutdown();

        assert_eq!(transport.attempts.load(Ordering::SeqCst), 3);
        assert_eq!(transport.sent.lock().len(), 1);
    }

    #[test]
    fn endpoint_normalization() {
        assert_eq!(
            normalize_endpoint("https://audit.example.com/").as_deref(),
            Some("https://audit.example.com/api/v1/ai/audit")
        );
        assert_eq!(
            normalize_endpoint("https://audit.example.com/api/v1/ai/audit").as_deref(),
            Some("https://audit.example.com/api/v1/ai/audit")
        );
        assert_eq!(normalize_endpoint("   "), None);
    }

    #[test]
    fn chain_links_and_is_deterministic() {
        let sink = Arc::new(MemoryAuditSink::new());
        let pipeline = AuditPipeline::new(0, "").with_sink(sink.clone());
        pipeline.record(&json!({"event":"a"}));
        pipeline.record(&json!({"event":"b"}));

        let events = sink.events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["seq"], 1);
        assert_eq!(events[0]["prev_hash"], "");
        assert!(events[0]["hash"].as_str().unwrap().len() == 64);
        assert_eq!(events[1]["seq"], 2);
        assert_eq!(events[1]["prev_hash"], events[0]["hash"]);
    }

    #[test]
    fn hash_detects_tampering() {
        let event = json!({"seq":1,"prev_hash":"","event":"x"});
        let hash = AuditPipeline::hash_of("", &event);
        let mut tampered = event.clone();
        tampered["event"] = json!("y");
        assert_ne!(hash, AuditPipeline::hash_of("", &tampered));
    }

    #[test]
    fn jsonl_sink_persists_and_reloads_chain() {
        let path = std::env::temp_dir().join(format!(
            "rebleach-audit-test-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let pipeline = AuditPipeline::new(0, "").with_sink(Arc::new(JsonlSink::new(&path)));
        pipeline.record(&json!({"event":"start"}));
        pipeline.record(&json!({"event":"done"}));

        let (seq, prev_hash) = last_chain_state(&path);
        assert_eq!(seq, 2);
        assert!(!prev_hash.is_empty());

        let lines: Vec<Value> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["prev_hash"], lines[0]["hash"]);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn non_object_events_are_wrapped() {
        let sink = Arc::new(MemoryAuditSink::new());
        let pipeline = AuditPipeline::new(0, "").with_sink(sink.clone());
        pipeline.record(&json!("plain"));
        let events = sink.events();
        assert_eq!(events[0]["event"], "plain");
        assert_eq!(events[0]["seq"], 1);
    }
}
