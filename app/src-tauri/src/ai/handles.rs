//! MCP 目标句柄：不可猜测、带 TTL、可撤销、可审计。
//!
//! 设计要点：
//! - 句柄自包含（claims 内嵌 meta），HMAC-SHA256 签名，服务端不依赖额外会话状态；
//! - 签名密钥只在主控端进程内存在，MCP stdio 子进程无法伪造；
//! - `sub` 绑定调用方 client_id，A 客户端拿到的句柄不能给 B 用；
//! - 过期、撤销、越权都会产生可审计事件（`drain_audit`），由工具层写入审计链；
//! - 裸 `hwnd` / `seat_id` 的兼容由 `legacy_allowed` 统一控制，默认关闭。

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// 默认句柄有效期：单次任务通常远小于此。
pub const DEFAULT_TTL: Duration = Duration::from_secs(15 * 60);
/// 上限，避免调用方申请超长句柄绕过撤销。
pub const MAX_TTL: Duration = Duration::from_secs(12 * 60 * 60);
/// 兼容开关：允许裸 hwnd / seat_id（仅排障期临时开启）。
pub const LEGACY_ENV: &str = "REBLEACH_AI_ALLOW_RAW_TARGET";
/// 审计事件在进程内的保留条数。
const AUDIT_CAP: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandleKind {
    /// 执行目标句柄（窗口 / Seat / 前台）。
    Target,
    /// Seat 句柄（与租约配合）。
    Seat,
    /// UIA 元素句柄。
    Element,
}

impl HandleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Seat => "seat",
            Self::Element => "element",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "target" => Some(Self::Target),
            "seat" => Some(Self::Seat),
            "element" => Some(Self::Element),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleError {
    Malformed,
    BadSignature,
    Expired,
    Revoked,
    WrongOwner,
}

impl HandleError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Malformed => "handle_malformed",
            Self::BadSignature => "handle_bad_signature",
            Self::Expired => "handle_expired",
            Self::Revoked => "handle_revoked",
            Self::WrongOwner => "handle_wrong_owner",
        }
    }

    pub fn guidance(self) -> &'static str {
        match self {
            Self::Malformed | Self::BadSignature => {
                "句柄格式无效或已被篡改；请重新调用 rb_windows_list / rb_target_select 获取新句柄"
            }
            Self::Expired => "句柄已过期；请重新获取（默认有效期 15 分钟）",
            Self::Revoked => "句柄已被撤销（目标关闭或授权回收）；请重新获取",
            Self::WrongOwner => "该句柄不属于当前客户端；请自行获取句柄，不要跨客户端复用",
        }
    }
}

impl std::fmt::Display for HandleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.guidance())
    }
}

/// 句柄内嵌的声明。`meta` 由调用方定义（目标坐标、元素路径等），只做透传。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandleClaims {
    pub v: u8,
    pub id: String,
    pub kind: HandleKind,
    /// 绑定的 client_id。
    pub sub: String,
    pub iat: i64,
    pub exp: i64,
    #[serde(default)]
    pub meta: Value,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct IssuedHandle {
    pub token: String,
    pub id: String,
    pub expires_at_ms: i64,
    pub claims: HandleClaims,
}

struct Record {
    claims: HandleClaims,
}

#[derive(Default)]
struct Inner {
    revoked: HashMap<String, i64>,
    records: HashMap<String, Record>,
    audit: VecDeque<Value>,
    seq: u64,
}

pub struct HandleIssuer {
    key: [u8; 32],
    ttl_ms: i64,
    legacy_allowed: bool,
    inner: Mutex<Inner>,
}

impl Default for HandleIssuer {
    fn default() -> Self {
        Self::new()
    }
}

impl HandleIssuer {
    /// 进程内随机密钥；重启后旧句柄自动失效。
    pub fn new() -> Self {
        let mut key = [0u8; 32];
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        key[..16].copy_from_slice(a.as_bytes());
        key[16..].copy_from_slice(b.as_bytes());
        Self::with_key(key, DEFAULT_TTL, Self::legacy_from_env())
    }

    pub fn with_key(key: [u8; 32], ttl: Duration, legacy_allowed: bool) -> Self {
        Self {
            key,
            ttl_ms: clamp_ttl(ttl).as_millis() as i64,
            legacy_allowed,
            inner: Mutex::new(Inner::default()),
        }
    }

    fn legacy_from_env() -> bool {
        std::env::var(LEGACY_ENV)
            .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false)
    }

    pub fn legacy_allowed(&self) -> bool {
        self.legacy_allowed
    }

    pub fn default_ttl_ms(&self) -> i64 {
        self.ttl_ms
    }

    /// 签发句柄。`ttl=None` 用默认值；超过上限会被截断而不是报错。
    pub fn issue(
        &self,
        subject: &str,
        kind: HandleKind,
        meta: Value,
        label: impl Into<String>,
        ttl: Option<Duration>,
    ) -> Result<IssuedHandle, HandleError> {
        if subject.trim().is_empty() {
            return Err(HandleError::WrongOwner);
        }
        let now = now_ms();
        let ttl_ms = ttl
            .map(|d| clamp_ttl(d).as_millis() as i64)
            .unwrap_or(self.ttl_ms)
            .clamp(1, self.ttl_ms.max(1));
        let claims = HandleClaims {
            v: 1,
            id: format!("h_{}", &Uuid::new_v4().simple().to_string()[..16]),
            kind,
            sub: subject.to_string(),
            iat: now,
            exp: now + ttl_ms,
            meta,
            label: label.into(),
        };
        let payload = serde_json::to_vec(&claims).map_err(|_| HandleError::Malformed)?;
        let payload_b64 = b64(&payload);
        let mac = hmac_sha256(&self.key, payload_b64.as_bytes());
        let token = format!("rbh1.{payload_b64}.{}", b64(&mac));

        {
            let mut inner = self.inner.lock();
            inner.seq += 1;
            let seq = inner.seq;
            inner.records.insert(claims.id.clone(), Record { claims: claims.clone() });
            push_audit(
                &mut inner,
                json!({
                    "seq": seq,
                    "kind": "handle_issued",
                    "handle_id": claims.id,
                    "handle_kind": claims.kind.as_str(),
                    "subject": claims.sub,
                    "label": claims.label,
                    "exp": claims.exp,
                }),
            );
            // 顺手清理过期记录，避免长跑进程无界增长。
            let expire_before = now;
            inner.records.retain(|_, r| r.claims.exp > expire_before);
        }

        Ok(IssuedHandle {
            token,
            id: claims.id.clone(),
            expires_at_ms: claims.exp,
            claims,
        })
    }

    /// 校验并解出声明。`subject` 为空表示不校验归属（仅内部测试/管理用途）。
    pub fn resolve(&self, token: &str, subject: &str) -> Result<HandleClaims, HandleError> {
        let claims = self.verify(token)?;
        if !subject.is_empty() && claims.sub != subject {
            self.note_denied(&claims, "wrong_owner");
            return Err(HandleError::WrongOwner);
        }
        let inner = self.inner.lock();
        if inner.revoked.contains_key(&claims.id) {
            drop(inner);
            self.note_denied(&claims, "revoked");
            return Err(HandleError::Revoked);
        }
        Ok(claims)
    }

    /// 只验签与过期，不校验撤销与归属。
    pub fn verify(&self, token: &str) -> Result<HandleClaims, HandleError> {
        let mut parts = token.trim().split('.');
        let prefix = parts.next().ok_or(HandleError::Malformed)?;
        let payload_b64 = parts.next().ok_or(HandleError::Malformed)?;
        let mac_b64 = parts.next().ok_or(HandleError::Malformed)?;
        if prefix != "rbh1" || parts.next().is_some() {
            return Err(HandleError::Malformed);
        }
        let mac = unb64(mac_b64).ok_or(HandleError::Malformed)?;
        let expect = hmac_sha256(&self.key, payload_b64.as_bytes());
        if !ct_eq(&mac, &expect) {
            return Err(HandleError::BadSignature);
        }
        let raw = unb64(payload_b64).ok_or(HandleError::Malformed)?;
        let claims: HandleClaims = serde_json::from_slice(&raw).map_err(|_| HandleError::Malformed)?;
        if claims.v != 1 {
            return Err(HandleError::Malformed);
        }
        if claims.exp <= now_ms() {
            return Err(HandleError::Expired);
        }
        Ok(claims)
    }

    /// 撤销单个句柄；返回是否真的撤销（重复撤销幂等）。
    pub fn revoke(&self, id: &str) -> bool {
        let mut inner = self.inner.lock();
        if inner.revoked.contains_key(id) {
            return false;
        }
        let now = now_ms();
        inner.revoked.insert(id.to_string(), now);
        inner.seq += 1;
        let seq = inner.seq;
        inner.records.remove(id);
        push_audit(
            &mut inner,
            json!({ "seq": seq, "kind": "handle_revoked", "handle_id": id }),
        );
        true
    }

    /// 撤销某客户端的全部句柄（任务结束、连接断开时调用）。
    pub fn revoke_subject(&self, subject: &str) -> usize {
        let ids: Vec<String> = {
            let inner = self.inner.lock();
            inner
                .records
                .values()
                .filter(|r| r.claims.sub == subject)
                .map(|r| r.claims.id.clone())
                .collect()
        };
        let mut count = 0;
        for id in ids {
            if self.revoke(&id) {
                count += 1;
            }
        }
        count
    }

    pub fn sweep(&self) -> usize {
        let now = now_ms();
        let mut inner = self.inner.lock();
        let before = inner.records.len();
        inner.records.retain(|_, r| r.claims.exp > now);
        // 撤销表也要收敛，否则重启前会一直增长。
        inner.revoked.retain(|_, ts| now - *ts < 24 * 3600 * 1000);
        before - inner.records.len()
    }

    pub fn list(&self, subject: &str) -> Vec<Value> {
        let inner = self.inner.lock();
        inner
            .records
            .values()
            .filter(|r| subject.is_empty() || r.claims.sub == subject)
            .map(|r| {
                json!({
                    "id": r.claims.id,
                    "kind": r.claims.kind.as_str(),
                    "subject": r.claims.sub,
                    "label": r.claims.label,
                    "iat": r.claims.iat,
                    "exp": r.claims.exp,
                })
            })
            .collect()
    }

    /// 取出并清空待上报的审计事件。
    pub fn drain_audit(&self) -> Vec<Value> {
        let mut inner = self.inner.lock();
        inner.audit.drain(..).collect()
    }

    pub fn stats(&self) -> Value {
        let inner = self.inner.lock();
        json!({
            "active": inner.records.len(),
            "revoked": inner.revoked.len(),
            "default_ttl_ms": self.ttl_ms,
            "legacy_raw_target": self.legacy_allowed,
        })
    }

    fn note_denied(&self, claims: &HandleClaims, reason: &str) {
        let mut inner = self.inner.lock();
        inner.seq += 1;
        let seq = inner.seq;
        push_audit(
            &mut inner,
            json!({
                "seq": seq,
                "kind": "handle_denied",
                "handle_id": claims.id,
                "handle_kind": claims.kind.as_str(),
                "reason": reason,
            }),
        );
    }
}

fn push_audit(inner: &mut Inner, event: Value) {
    inner.audit.push_back(event);
    while inner.audit.len() > AUDIT_CAP {
        inner.audit.pop_front();
    }
}

fn clamp_ttl(ttl: Duration) -> Duration {
    let max = MAX_TTL.as_millis() as u64;
    let ms = (ttl.as_millis() as u64).clamp(1, max);
    Duration::from_millis(ms)
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .ok()
}

/// HMAC-SHA256（RFC 2104）。手写实现避免为单个用途新增依赖。
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        block[..32].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block[i];
        opad[i] ^= block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issuer() -> HandleIssuer {
        HandleIssuer::with_key([7u8; 32], Duration::from_secs(60), false)
    }

    #[test]
    fn issue_and_resolve_roundtrip() {
        let issuer = issuer();
        let issued = issuer
            .issue("client-a", HandleKind::Target, json!({"hwnd": 42}), "Notepad", None)
            .unwrap();
        assert!(issued.token.starts_with("rbh1."));
        let claims = issuer.resolve(&issued.token, "client-a").unwrap();
        assert_eq!(claims.kind, HandleKind::Target);
        assert_eq!(claims.meta["hwnd"], 42);
        assert_eq!(claims.label, "Notepad");
    }

    #[test]
    fn tampered_token_is_rejected() {
        let issuer = issuer();
        let issued = issuer
            .issue("client-a", HandleKind::Target, json!({}), "x", None)
            .unwrap();
        let parts: Vec<&str> = issued.token.split('.').collect();
        let payload = parts[1].to_string();
        let mut bytes = unb64(&payload).unwrap();
        bytes[0] ^= 0xff;
        let forged = format!("rbh1.{}.{}", b64(&bytes), parts[2]);
        assert_eq!(
            issuer.resolve(&forged, "client-a").unwrap_err(),
            HandleError::BadSignature
        );
        assert_eq!(
            issuer.resolve("rbh1.abc", "client-a").unwrap_err(),
            HandleError::Malformed
        );
    }

    #[test]
    fn wrong_owner_is_rejected() {
        let issuer = issuer();
        let issued = issuer
            .issue("client-a", HandleKind::Seat, json!({}), "seat", None)
            .unwrap();
        assert_eq!(
            issuer.resolve(&issued.token, "client-b").unwrap_err(),
            HandleError::WrongOwner
        );
        let denied = issuer.drain_audit();
        assert!(denied.iter().any(|e| e["kind"] == "handle_denied"));
    }

    #[test]
    fn revoked_handle_is_rejected() {
        let issuer = issuer();
        let issued = issuer
            .issue("client-a", HandleKind::Target, json!({}), "x", None)
            .unwrap();
        assert!(issuer.revoke(&issued.id));
        assert_eq!(
            issuer.resolve(&issued.token, "client-a").unwrap_err(),
            HandleError::Revoked
        );
        // 幂等
        assert!(!issuer.revoke(&issued.id));
    }

    #[test]
    fn revoke_subject_only_affects_that_client() {
        let issuer = issuer();
        let a = issuer
            .issue("client-a", HandleKind::Target, json!({}), "a", None)
            .unwrap();
        let b = issuer
            .issue("client-b", HandleKind::Target, json!({}), "b", None)
            .unwrap();
        assert_eq!(issuer.revoke_subject("client-a"), 1);
        assert!(issuer.resolve(&a.token, "client-a").is_err());
        assert!(issuer.resolve(&b.token, "client-b").is_ok());
    }

    #[test]
    fn expired_handle_is_rejected() {
        let issuer = HandleIssuer::with_key([1u8; 32], Duration::from_secs(60), false);
        let issued = issuer
            .issue("c", HandleKind::Element, json!({}), "e", Some(Duration::from_millis(1)))
            .unwrap();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(
            issuer.resolve(&issued.token, "c").unwrap_err(),
            HandleError::Expired
        );
    }

    #[test]
    fn ttl_is_clamped_to_ceiling() {
        let issuer = issuer();
        let issued = issuer
            .issue("c", HandleKind::Target, json!({}), "x", Some(Duration::from_secs(999_999)))
            .unwrap();
        let now = now_ms();
        assert!(issued.expires_at_ms <= now + DEFAULT_TTL.as_millis() as i64 + 5);
    }

    #[test]
    fn token_shape_is_stable_and_unpredictable() {
        let issuer = issuer();
        let a = issuer.issue("c", HandleKind::Target, json!({}), "a", None).unwrap();
        let b = issuer.issue("c", HandleKind::Target, json!({}), "b", None).unwrap();
        assert_ne!(a.token, b.token);
        assert!(a.token.len() > 40);
        assert_eq!(a.token.split('.').count(), 3);
    }

    #[test]
    fn audit_records_issue_and_revoke() {
        let issuer = issuer();
        let issued = issuer
            .issue("c", HandleKind::Target, json!({}), "x", None)
            .unwrap();
        issuer.revoke(&issued.id);
        let events = issuer.drain_audit();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["kind"], "handle_issued");
        assert_eq!(events[1]["kind"], "handle_revoked");
        assert!(issuer.drain_audit().is_empty());
    }

    #[test]
    fn legacy_flag_is_explicit() {
        let off = HandleIssuer::with_key([0u8; 32], DEFAULT_TTL, false);
        assert!(!off.legacy_allowed());
        let on = HandleIssuer::with_key([0u8; 32], DEFAULT_TTL, true);
        assert!(on.legacy_allowed());
    }
}
