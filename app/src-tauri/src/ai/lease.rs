//! Seat 租约：一机一 seat 的互斥、排队、续租与过期回收。
//!
//! Windows 同时只允许一个连接中的子会话，因此多个智能体必须排队使用同一个
//! Seat。本模块只做互斥与排队，不关心 Seat 内部实现；`TargetRouter` 在执行
//! Seat 目标前校验租约，`rb_seat_*` 工具负责获取/续租/释放。
//!
//! 语义：
//! - 同一 owner 重复 acquire 视为续租（幂等），避免自己把自己挡住；
//! - `wait_ms=0` 立即返回 `Busy`（附持有者与剩余时间），由调用方决定是否等待；
//! - 排队等待按 FIFO 记录位置，超时返回 `Timeout` 并附带位置；
//! - 释放只允许持有者本人；过期租约由 `sweep` 回收，不依赖调用方守规矩。

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub const DEFAULT_TTL_MS: i64 = 120_000;
pub const MAX_TTL_MS: i64 = 30 * 60_000;
/// 排队轮询间隔：够快，又不至于把 CPU 打满。
const POLL_MS: u64 = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub seat_id: String,
    pub owner: String,
    pub task_id: String,
    pub acquired_at_ms: i64,
    pub expires_at_ms: i64,
    pub renewals: u32,
}

impl Lease {
    pub fn remaining_ms(&self, now: i64) -> i64 {
        (self.expires_at_ms - now).max(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    /// 已被别人持有；`expires_in_ms` 便于调用方决定等待多久。
    Busy {
        holder: String,
        expires_in_ms: i64,
        queue_position: usize,
    },
    /// 排队等待超时。
    Timeout {
        queue_position: usize,
        waited_ms: u64,
    },
    NotFound,
    NotOwner { holder: String },
    SeatMismatch { expected: String, actual: String },
}

impl LeaseError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Busy { .. } => "lease_busy",
            Self::Timeout { .. } => "lease_timeout",
            Self::NotFound => "lease_not_found",
            Self::NotOwner { .. } => "lease_not_owner",
            Self::SeatMismatch { .. } => "lease_seat_mismatch",
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Busy {
                holder,
                expires_in_ms,
                queue_position,
            } => json!({
                "error": self.code(),
                "holder": holder,
                "expires_in_ms": expires_in_ms,
                "queue_position": queue_position,
                "guidance": "Seat 正被其他智能体使用；可稍后重试，或用 rb_seat_lease 带 wait_ms 排队。"
            }),
            Self::Timeout {
                queue_position,
                waited_ms,
            } => json!({
                "error": self.code(),
                "queue_position": queue_position,
                "waited_ms": waited_ms,
                "guidance": "排队超时，未获得 Seat；请缩短等待或稍后重试，不要假设已获得控制权。"
            }),
            Self::NotFound => json!({
                "error": self.code(),
                "guidance": "租约不存在或已过期；请重新 acquire。"
            }),
            Self::NotOwner { holder } => json!({
                "error": self.code(),
                "holder": holder,
                "guidance": "只有租约持有者可以续租或释放。"
            }),
            Self::SeatMismatch { expected, actual } => json!({
                "error": self.code(),
                "expected": expected,
                "actual": actual,
                "guidance": "租约与目标 Seat 不匹配。"
            }),
        }
    }
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_json())
    }
}

#[derive(Debug, Clone)]
pub struct LeaseRequest {
    pub seat_id: String,
    pub owner: String,
    pub task_id: String,
    pub ttl_ms: Option<i64>,
    /// 0 表示不等待；>0 时最多等待这么久。
    pub wait_ms: u64,
}

impl LeaseRequest {
    pub fn new(seat_id: impl Into<String>, owner: impl Into<String>, task_id: impl Into<String>) -> Self {
        Self {
            seat_id: seat_id.into(),
            owner: owner.into(),
            task_id: task_id.into(),
            ttl_ms: None,
            wait_ms: 0,
        }
    }

    pub fn with_wait(mut self, wait_ms: u64) -> Self {
        self.wait_ms = wait_ms;
        self
    }

    pub fn with_ttl(mut self, ttl_ms: i64) -> Self {
        self.ttl_ms = Some(ttl_ms);
        self
    }
}

#[derive(Debug, Clone)]
pub struct AcquireOutcome {
    pub lease: Lease,
    pub waited_ms: u64,
    pub queue_position: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseStatus {
    pub seat_id: String,
    pub holder: Option<String>,
    pub lease: Option<Lease>,
    pub queue: Vec<String>,
    pub expires_in_ms: Option<i64>,
}

struct Inner {
    leases: HashMap<String, Lease>,
    by_id: HashMap<String, String>,
    queue: VecDeque<String>,
    events: Vec<Value>,
}

pub struct LeaseManager {
    inner: Mutex<Inner>,
    default_ttl_ms: i64,
    max_ttl_ms: i64,
}

impl Default for LeaseManager {
    fn default() -> Self {
        Self::new(DEFAULT_TTL_MS)
    }
}

impl LeaseManager {
    pub fn new(default_ttl_ms: i64) -> Self {
        Self {
            inner: Mutex::new(Inner {
                leases: HashMap::new(),
                by_id: HashMap::new(),
                queue: VecDeque::new(),
                events: Vec::new(),
            }),
            default_ttl_ms: default_ttl_ms.clamp(1_000, MAX_TTL_MS),
            max_ttl_ms: MAX_TTL_MS,
        }
    }

    /// 非阻塞获取；已有同 owner 租约时直接续租。
    pub fn try_acquire(&self, req: &LeaseRequest) -> Result<AcquireOutcome, LeaseError> {
        let now = now_ms();
        let mut inner = self.inner.lock();
        sweep_locked(&mut inner, now);

        if let Some(existing) = inner.leases.get(&req.seat_id).cloned() {
            if existing.owner == req.owner {
                let lease = renew_locked(&mut inner, &existing, req.ttl_ms, self.default_ttl_ms, self.max_ttl_ms, now);
                return Ok(AcquireOutcome {
                    lease,
                    waited_ms: 0,
                    queue_position: 0,
                });
            }
            return Err(LeaseError::Busy {
                holder: existing.owner.clone(),
                expires_in_ms: existing.remaining_ms(now),
                queue_position: inner.queue.iter().position(|o| o == &req.owner).map(|p| p + 1).unwrap_or(0),
            });
        }

        // 同一 owner 的旧租约（其他 seat）先回收，避免一人占多席。
        let stale: Vec<(String, String)> = inner
            .leases
            .values()
            .filter(|l| l.owner == req.owner)
            .map(|l| (l.seat_id.clone(), l.id.clone()))
            .collect();
        for (seat, id) in stale {
            inner.leases.remove(&seat);
            inner.by_id.remove(&id);
        }

        let lease = make_lease(req, now, self.default_ttl_ms, self.max_ttl_ms);
        inner.leases.insert(req.seat_id.clone(), lease.clone());
        inner.by_id.insert(lease.id.clone(), req.seat_id.clone());
        let position = inner.queue.iter().position(|o| o == &req.owner).map(|p| p + 1).unwrap_or(0);
        inner.queue.retain(|o| o != &req.owner);
        push_event(
            &mut inner,
            json!({
                "kind": "lease_acquired",
                "seat_id": lease.seat_id,
                "lease_id": lease.id,
                "owner": lease.owner,
                "expires_at_ms": lease.expires_at_ms,
            }),
        );
        Ok(AcquireOutcome {
            lease,
            waited_ms: 0,
            queue_position: position,
        })
    }

    /// 异步获取：`wait_ms>0` 时按 FIFO 排队轮询。
    pub async fn acquire(&self, req: LeaseRequest) -> Result<AcquireOutcome, LeaseError> {
        let started = std::time::Instant::now();
        match self.try_acquire(&req) {
            Ok(mut outcome) => {
                outcome.waited_ms = started.elapsed().as_millis() as u64;
                return Ok(outcome);
            }
            Err(LeaseError::Busy { .. }) if req.wait_ms == 0 => {
                return self.try_acquire(&req);
            }
            Err(LeaseError::Busy { .. }) => {}
            Err(other) => return Err(other),
        }

        {
            let mut inner = self.inner.lock();
            if !inner.queue.iter().any(|o| o == &req.owner) {
                inner.queue.push_back(req.owner.clone());
            }
        }

        let deadline = started + Duration::from_millis(req.wait_ms);
        loop {
            if std::time::Instant::now() >= deadline {
                let mut inner = self.inner.lock();
                let position = inner
                    .queue
                    .iter()
                    .position(|o| o == &req.owner)
                    .map(|p| p + 1)
                    .unwrap_or(0);
                inner.queue.retain(|o| o != &req.owner);
                return Err(LeaseError::Timeout {
                    queue_position: position,
                    waited_ms: started.elapsed().as_millis() as u64,
                });
            }
            tokio::time::sleep(Duration::from_millis(POLL_MS)).await;
            match self.try_acquire(&req) {
                Ok(mut outcome) => {
                    outcome.waited_ms = started.elapsed().as_millis() as u64;
                    return Ok(outcome);
                }
                Err(LeaseError::Busy { .. }) => continue,
                Err(other) => return Err(other),
            }
        }
    }

    pub fn renew(&self, lease_id: &str, owner: &str, ttl_ms: Option<i64>) -> Result<Lease, LeaseError> {
        let now = now_ms();
        let mut inner = self.inner.lock();
        let seat_id = inner
            .by_id
            .get(lease_id)
            .cloned()
            .ok_or(LeaseError::NotFound)?;
        let lease = inner.leases.get(&seat_id).cloned().ok_or(LeaseError::NotFound)?;
        if lease.owner != owner {
            return Err(LeaseError::NotOwner {
                holder: lease.owner.clone(),
            });
        }
        let renewed = renew_locked(&mut inner, &lease, ttl_ms, self.default_ttl_ms, self.max_ttl_ms, now);
        push_event(
            &mut inner,
            json!({
                "kind": "lease_renewed",
                "seat_id": renewed.seat_id,
                "lease_id": renewed.id,
                "owner": renewed.owner,
                "expires_at_ms": renewed.expires_at_ms,
                "renewals": renewed.renewals,
            }),
        );
        Ok(renewed)
    }

    pub fn release(&self, lease_id: &str, owner: &str) -> Result<Lease, LeaseError> {
        let mut inner = self.inner.lock();
        let seat_id = inner
            .by_id
            .get(lease_id)
            .cloned()
            .ok_or(LeaseError::NotFound)?;
        let lease = inner.leases.get(&seat_id).cloned().ok_or(LeaseError::NotFound)?;
        if lease.owner != owner {
            return Err(LeaseError::NotOwner {
                holder: lease.owner.clone(),
            });
        }
        inner.leases.remove(&seat_id);
        inner.by_id.remove(lease_id);
        inner.queue.retain(|o| o != owner);
        push_event(
            &mut inner,
            json!({
                "kind": "lease_released",
                "seat_id": lease.seat_id,
                "lease_id": lease.id,
                "owner": lease.owner,
            }),
        );
        Ok(lease)
    }

    /// 释放某 owner 的全部租约（任务结束/连接断开时兜底）。
    pub fn release_owner(&self, owner: &str) -> usize {
        let ids: Vec<String> = {
            let inner = self.inner.lock();
            inner
                .leases
                .values()
                .filter(|l| l.owner == owner)
                .map(|l| l.id.clone())
                .collect()
        };
        let mut count = 0;
        for id in ids {
            if self.release(&id, owner).is_ok() {
                count += 1;
            }
        }
        count
    }

    /// 校验某 owner 是否持有该 seat 的有效租约。
    pub fn validate(&self, seat_id: &str, owner: &str, lease_id: Option<&str>) -> Result<Lease, LeaseError> {
        let now = now_ms();
        let mut inner = self.inner.lock();
        sweep_locked(&mut inner, now);
        let lease = inner.leases.get(seat_id).cloned().ok_or(LeaseError::NotFound)?;
        if lease.owner != owner {
            return Err(LeaseError::NotOwner {
                holder: lease.owner.clone(),
            });
        }
        if let Some(expected) = lease_id
            && expected != lease.id.as_str()
        {
            return Err(LeaseError::SeatMismatch {
                expected: expected.to_string(),
                actual: lease.id.clone(),
            });
        }
        Ok(lease)
    }

    pub fn status(&self, seat_id: &str) -> LeaseStatus {
        let now = now_ms();
        let mut inner = self.inner.lock();
        sweep_locked(&mut inner, now);
        match inner.leases.get(seat_id).cloned() {
            Some(lease) => LeaseStatus {
                seat_id: seat_id.to_string(),
                holder: Some(lease.owner.clone()),
                expires_in_ms: Some(lease.remaining_ms(now)),
                lease: Some(lease),
                queue: inner.queue.iter().cloned().collect(),
            },
            None => LeaseStatus {
                seat_id: seat_id.to_string(),
                holder: None,
                lease: None,
                expires_in_ms: None,
                queue: inner.queue.iter().cloned().collect(),
            },
        }
    }

    /// 回收过期租约并返回回收数量。
    pub fn sweep(&self) -> usize {
        let now = now_ms();
        let mut inner = self.inner.lock();
        sweep_locked(&mut inner, now)
    }

    /// 取出待上报的租约事件（acquired/renewed/released/expired）。
    pub fn drain_events(&self) -> Vec<Value> {
        let mut inner = self.inner.lock();
        std::mem::take(&mut inner.events)
    }
}

fn make_lease(req: &LeaseRequest, now: i64, default_ttl: i64, max_ttl: i64) -> Lease {
    let ttl = req.ttl_ms.unwrap_or(default_ttl).clamp(1_000, max_ttl);
    Lease {
        id: format!("ls_{}", &Uuid::new_v4().simple().to_string()[..16]),
        seat_id: req.seat_id.clone(),
        owner: req.owner.clone(),
        task_id: req.task_id.clone(),
        acquired_at_ms: now,
        expires_at_ms: now + ttl,
        renewals: 0,
    }
}

fn renew_locked(
    inner: &mut Inner,
    lease: &Lease,
    ttl_ms: Option<i64>,
    default_ttl: i64,
    max_ttl: i64,
    now: i64,
) -> Lease {
    let ttl = ttl_ms.unwrap_or(default_ttl).clamp(1_000, max_ttl);
    let mut renewed = lease.clone();
    renewed.expires_at_ms = now + ttl;
    renewed.renewals = renewed.renewals.saturating_add(1);
    inner.leases.insert(renewed.seat_id.clone(), renewed.clone());
    renewed
}

fn sweep_locked(inner: &mut Inner, now: i64) -> usize {
    let expired: Vec<String> = inner
        .leases
        .values()
        .filter(|l| l.expires_at_ms <= now)
        .map(|l| l.seat_id.clone())
        .collect();
    for seat_id in &expired {
        if let Some(lease) = inner.leases.remove(seat_id) {
            inner.by_id.remove(&lease.id);
            inner.queue.retain(|o| o != &lease.owner);
            push_event(
                inner,
                json!({
                    "kind": "lease_expired",
                    "seat_id": lease.seat_id,
                    "lease_id": lease.id,
                    "owner": lease.owner,
                }),
            );
        }
    }
    expired.len()
}

fn push_event(inner: &mut Inner, event: Value) {
    inner.events.push(event);
    while inner.events.len() > 256 {
        inner.events.remove(0);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mgr() -> LeaseManager {
        LeaseManager::new(120_000)
    }

    #[test]
    fn acquire_is_exclusive() {
        let m = mgr();
        let a = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-a", "task-a"))
            .unwrap();
        assert!(a.lease.id.starts_with("ls_"));
        let err = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-b", "task-b"))
            .unwrap_err();
        match err {
            LeaseError::Busy { holder, .. } => assert_eq!(holder, "agent-a"),
            other => panic!("应为 Busy: {other:?}"),
        }
    }

    #[test]
    fn same_owner_is_idempotent_renew() {
        let m = mgr();
        let first = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t"))
            .unwrap();
        let second = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t"))
            .unwrap();
        assert_eq!(first.lease.id, second.lease.id);
        assert_eq!(second.lease.renewals, 1);
    }

    #[test]
    fn release_requires_owner() {
        let m = mgr();
        let a = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t"))
            .unwrap();
        assert!(matches!(
            m.release(&a.lease.id, "agent-b"),
            Err(LeaseError::NotOwner { .. })
        ));
        assert!(m.release(&a.lease.id, "agent-a").is_ok());
        assert!(matches!(m.release(&a.lease.id, "agent-a"), Err(LeaseError::NotFound)));
    }

    #[test]
    fn expiry_is_reclaimed() {
        let m = LeaseManager::new(120_000);
        let req = LeaseRequest::new("seat-a", "agent-a", "t").with_ttl(1_000);
        let a = m.try_acquire(&req).unwrap();
        assert_eq!(m.validate("seat-a", "agent-a", Some(&a.lease.id)).is_ok(), true);
        // 手动把租约改成已过期，避免测试里睡 1 秒。
        {
            let mut inner = m.inner.lock();
            let lease = inner.leases.get_mut("seat-a").unwrap();
            lease.expires_at_ms = now_ms() - 1;
        }
        assert_eq!(m.sweep(), 1);
        assert!(matches!(m.validate("seat-a", "agent-a", None), Err(LeaseError::NotFound)));
        let events = m.drain_events();
        assert!(events.iter().any(|e| e["kind"] == "lease_expired"));
    }

    #[test]
    fn lease_does_not_leak_across_seats() {
        let m = mgr();
        m.try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t")).unwrap();
        assert!(matches!(
            m.validate("seat-b", "agent-a", None),
            Err(LeaseError::NotFound)
        ));
    }

    #[test]
    fn status_reports_holder_and_queue() {
        let m = mgr();
        let a = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t"))
            .unwrap();
        {
            let mut inner = m.inner.lock();
            inner.queue.push_back("agent-b".into());
        }
        let status = m.status("seat-a");
        assert_eq!(status.holder.as_deref(), Some("agent-a"));
        assert_eq!(status.queue, vec!["agent-b".to_string()]);
        assert!(status.expires_in_ms.unwrap() > 0);
        assert_eq!(status.lease.unwrap().id, a.lease.id);
    }

    #[tokio::test]
    async fn queued_acquire_waits_for_release() {
        let m = std::sync::Arc::new(mgr());
        let a = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t"))
            .unwrap();
        let waiter = {
            let m = m.clone();
            tokio::spawn(async move {
                m.acquire(LeaseRequest::new("seat-a", "agent-b", "t2").with_wait(2_000))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!waiter.is_finished());
        m.release(&a.lease.id, "agent-a").unwrap();
        let outcome = waiter.await.unwrap().unwrap();
        assert_eq!(outcome.lease.owner, "agent-b");
    }

    #[tokio::test]
    async fn queued_acquire_times_out_with_position() {
        let m = std::sync::Arc::new(mgr());
        let _a = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t"))
            .unwrap();
        let err = m
            .acquire(LeaseRequest::new("seat-a", "agent-c", "t").with_wait(150))
            .await
            .unwrap_err();
        match err {
            LeaseError::Timeout { queue_position, .. } => assert!(queue_position >= 1),
            other => panic!("应为 Timeout: {other:?}"),
        }
    }

    #[test]
    fn release_owner_cleans_everything() {
        let m = mgr();
        m.try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t")).unwrap();
        assert_eq!(m.release_owner("agent-a"), 1);
        assert!(m.status("seat-a").holder.is_none());
    }

    #[test]
    fn events_are_recorded_for_audit() {
        let m = mgr();
        let a = m
            .try_acquire(&LeaseRequest::new("seat-a", "agent-a", "t"))
            .unwrap();
        m.renew(&a.lease.id, "agent-a", None).unwrap();
        m.release(&a.lease.id, "agent-a").unwrap();
        let kinds: Vec<String> = m
            .drain_events()
            .iter()
            .map(|e| e["kind"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(kinds, vec!["lease_acquired", "lease_renewed", "lease_released"]);
    }
}
