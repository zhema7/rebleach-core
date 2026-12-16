//! AI 审计管线。
//!
//! 本地保持现有 `agent-audit.jsonl` 落盘，同时增加：
//! - 序号 + `prev_hash` + `hash` 的防篡改链；
//! - 可选的集中上送（`REBLEACH_AI_AUDIT_URL`），失败不阻塞 Agent；
//! - 可注入的 `AuditSink`，便于测试和后续接服务端 `ai_audit` 表。
//!
//! 注意：服务端接收端点不在本次改动范围内，客户端只负责按配置 POST 单条事件。

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const MAX_AUDIT_BYTES: u64 = 8 * 1024 * 1024;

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
        if let Some(http) = HttpSink::from_env() {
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

/// 集中审计上送。URL 为空时完全不创建线程；发送失败只丢弃该条事件，
/// 不阻塞 Agent 主循环（本地 JSONL 仍保留）。
pub struct HttpSink {
    tx: mpsc::Sender<Value>,
}

impl HttpSink {
    pub fn new(url: String, token: Option<String>) -> Self {
        let (tx, rx) = mpsc::channel::<Value>();
        thread::Builder::new()
            .name("rebleach-ai-audit".into())
            .spawn(move || {
                let client = reqwest::blocking::Client::builder()
                    .timeout(std::time::Duration::from_secs(5))
                    .build();
                let Ok(client) = client else {
                    return;
                };
                while let Ok(event) = rx.recv() {
                    let mut request = client.post(&url).json(&event);
                    if let Some(token) = &token {
                        request = request.bearer_auth(token);
                    }
                    let _ = request.send();
                }
            })
            .ok();
        Self { tx }
    }

    pub fn from_env() -> Option<Self> {
        let url = std::env::var("REBLEACH_AI_AUDIT_URL").ok()?;
        let url = url.trim().to_string();
        if url.is_empty() {
            return None;
        }
        let token = std::env::var("REBLEACH_AI_AUDIT_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        Some(Self::new(url, token))
    }
}

impl AuditSink for HttpSink {
    fn record(&self, event: &Value) {
        let _ = self.tx.send(event.clone());
    }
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
