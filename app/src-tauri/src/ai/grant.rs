//! 任务级授权（Task Grant）。
//!
//! Grant 是“这次任务允许做什么”的边界：工具、目标形态、风险上限、应用/域名白名单、
//! 步数与到期时间。它独立于模型输出，由宿主/用户创建，端侧和 MCP 层都必须检查。
//! 现有任务可以继续不注入 grant（`None`），行为保持兼容；新任务应逐步强制注入。

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::policy::Risk;
use super::target::ExecutionTarget;

/// 目标形态白名单，和 `ExecutionTarget` 的 kind 对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetMode {
    Foreground,
    Window,
    Seat,
}

impl TargetMode {
    pub fn of(target: &ExecutionTarget) -> Self {
        match target {
            ExecutionTarget::Foreground => Self::Foreground,
            ExecutionTarget::Window(_) => Self::Window,
            ExecutionTarget::Seat(_) => Self::Seat,
        }
    }
}

/// 一次任务的授权范围。字段为 `None` 表示“不额外限制”，而不是“全部禁止”。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskGrant {
    pub id: String,
    pub task_id: String,
    #[serde(default)]
    pub client_id: Option<String>,
    /// 允许的工具名；None = 允许全部（仍受风险上限约束）。
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// 允许操作的应用/进程名；None = 不限制。
    #[serde(default)]
    pub allowed_apps: Option<Vec<String>>,
    /// 允许访问的域名；None = 不限制。
    #[serde(default)]
    pub allowed_domains: Option<Vec<String>>,
    /// 允许的目标形态；None = 不限制。
    #[serde(default)]
    pub allowed_targets: Option<Vec<TargetMode>>,
    /// 风险上限：Read < Normal < High。
    #[serde(default = "default_risk_ceiling")]
    pub risk_ceiling: Risk,
    #[serde(default)]
    pub max_steps: Option<u32>,
    /// Unix 毫秒；None = 不过期。
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    #[serde(default)]
    pub revoked: bool,
}

fn default_risk_ceiling() -> Risk {
    Risk::High
}

impl TaskGrant {
    /// 仅用于测试/兼容路径：不限制工具与目标，风险上限 High，不自动过期。
    pub fn unbounded(task_id: impl Into<String>, client_id: Option<String>) -> Self {
        let task_id = task_id.into();
        Self {
            id: format!("grant-{task_id}"),
            task_id,
            client_id,
            allowed_tools: None,
            allowed_apps: None,
            allowed_domains: None,
            allowed_targets: None,
            risk_ceiling: Risk::High,
            max_steps: None,
            expires_at_ms: None,
            revoked: false,
        }
    }

    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_at_ms.is_some_and(|expires| now_ms >= expires)
    }

    /// 工具/风险/目标三件套的硬检查。应用与域名由调用方在拿到参数后调用
    /// `allows_app`/`allows_domain` 做二次检查。
    pub fn check(
        &self,
        tool: &str,
        risk: Risk,
        target: &ExecutionTarget,
        now_ms: i64,
    ) -> Result<(), GrantError> {
        if self.revoked {
            return Err(GrantError::Revoked);
        }
        if self.is_expired(now_ms) {
            return Err(GrantError::Expired);
        }
        if let Some(tools) = &self.allowed_tools
            && !tools.iter().any(|allowed| allowed == tool)
        {
            return Err(GrantError::ToolNotAllowed(tool.to_string()));
        }
        if risk > self.risk_ceiling {
            return Err(GrantError::RiskExceeded {
                actual: risk,
                ceiling: self.risk_ceiling,
            });
        }
        if let Some(targets) = &self.allowed_targets {
            let mode = TargetMode::of(target);
            if !targets.contains(&mode) {
                return Err(GrantError::TargetNotAllowed(mode));
            }
        }
        Ok(())
    }

    pub fn allows_app(&self, app: &str) -> bool {
        match &self.allowed_apps {
            None => true,
            Some(apps) => apps.iter().any(|allowed| allowed.eq_ignore_ascii_case(app)),
        }
    }

    pub fn allows_domain(&self, domain: &str) -> bool {
        match &self.allowed_domains {
            None => true,
            Some(domains) => domains.iter().any(|allowed| {
                allowed.eq_ignore_ascii_case(domain)
                    || domain
                        .to_ascii_lowercase()
                        .ends_with(&format!(".{}", allowed.to_ascii_lowercase()))
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantError {
    Revoked,
    Expired,
    ToolNotAllowed(String),
    TargetNotAllowed(TargetMode),
    RiskExceeded { actual: Risk, ceiling: Risk },
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Revoked => write!(f, "任务授权已被撤销"),
            Self::Expired => write!(f, "任务授权已过期"),
            Self::ToolNotAllowed(tool) => write!(f, "任务授权不允许工具 {tool}"),
            Self::TargetNotAllowed(mode) => write!(f, "任务授权不允许目标形态 {mode:?}"),
            Self::RiskExceeded { actual, ceiling } => write!(
                f,
                "任务风险 {} 超过授权上限 {}",
                actual.as_str(),
                ceiling.as_str()
            ),
        }
    }
}

impl std::error::Error for GrantError {}

/// Grant 存储接口。生产实现可以接服务端 grants 表；本模块只提供内存实现。
pub trait GrantStore: Send + Sync {
    fn get(&self, task_id: &str) -> Option<Arc<TaskGrant>>;
    fn put(&self, grant: TaskGrant);
    fn revoke(&self, task_id: &str) -> bool;
}

#[derive(Default)]
pub struct InMemoryGrantStore {
    grants: Mutex<HashMap<String, Arc<TaskGrant>>>,
}

impl InMemoryGrantStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_for_client(&self, client_id: &str) -> Option<Arc<TaskGrant>> {
        self.grants
            .lock()
            .values()
            .find(|grant| grant.client_id.as_deref() == Some(client_id) && !grant.revoked)
            .cloned()
    }

    pub fn snapshot(&self) -> Vec<TaskGrant> {
        self.grants
            .lock()
            .values()
            .map(|grant| grant.as_ref().clone())
            .collect()
    }
}

impl GrantStore for InMemoryGrantStore {
    fn get(&self, task_id: &str) -> Option<Arc<TaskGrant>> {
        self.grants.lock().get(task_id).cloned()
    }

    fn put(&self, grant: TaskGrant) {
        self.grants
            .lock()
            .insert(grant.task_id.clone(), Arc::new(grant));
    }

    fn revoke(&self, task_id: &str) -> bool {
        if let Some(grant) = self.grants.lock().get_mut(task_id) {
            let mut next = grant.as_ref().clone();
            next.revoked = true;
            *grant = Arc::new(next);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> ExecutionTarget {
        ExecutionTarget::Foreground
    }

    #[test]
    fn unbounded_grant_allows_all_risks() {
        let grant = TaskGrant::unbounded("t1", None);
        assert!(grant.check("rb_click", Risk::High, &target(), 0).is_ok());
    }

    #[test]
    fn tool_allowlist_is_enforced() {
        let mut grant = TaskGrant::unbounded("t1", None);
        grant.allowed_tools = Some(vec!["rb_screenshot".into()]);
        assert!(grant.check("rb_click", Risk::Read, &target(), 0).is_err());
        assert!(
            grant
                .check("rb_screenshot", Risk::Read, &target(), 0)
                .is_ok()
        );
    }

    #[test]
    fn risk_ceiling_is_enforced() {
        let mut grant = TaskGrant::unbounded("t1", None);
        grant.risk_ceiling = Risk::Normal;
        assert!(grant.check("rb_click", Risk::High, &target(), 0).is_err());
        assert!(grant.check("rb_click", Risk::Normal, &target(), 0).is_ok());
    }

    #[test]
    fn target_mode_is_enforced() {
        let mut grant = TaskGrant::unbounded("t1", None);
        grant.allowed_targets = Some(vec![TargetMode::Seat]);
        let seat = ExecutionTarget::Seat(super::super::target::SeatTarget { id: "s1".into() });
        assert!(grant.check("rb_click", Risk::Normal, &target(), 0).is_err());
        assert!(grant.check("rb_click", Risk::Normal, &seat, 0).is_ok());
    }

    #[test]
    fn expiry_and_revoke_are_enforced() {
        let mut grant = TaskGrant::unbounded("t1", None);
        grant.expires_at_ms = Some(100);
        assert!(matches!(
            grant.check("rb_click", Risk::Read, &target(), 100),
            Err(GrantError::Expired)
        ));
        grant.expires_at_ms = None;
        grant.revoked = true;
        assert!(matches!(
            grant.check("rb_click", Risk::Read, &target(), 0),
            Err(GrantError::Revoked)
        ));
    }

    #[test]
    fn app_and_domain_allowlists_match_case_insensitively() {
        let mut grant = TaskGrant::unbounded("t1", None);
        grant.allowed_apps = Some(vec!["msedge.exe".into()]);
        grant.allowed_domains = Some(vec!["example.com".into()]);
        assert!(grant.allows_app("MSEDGE.EXE"));
        assert!(!grant.allows_app("chrome.exe"));
        assert!(grant.allows_domain("example.com"));
        assert!(grant.allows_domain("app.example.com"));
        assert!(!grant.allows_domain("evil-example.com"));
    }

    #[test]
    fn store_put_get_revoke() {
        let store = InMemoryGrantStore::new();
        store.put(TaskGrant::unbounded("t1", Some("client-a".into())));
        assert!(store.get("t1").is_some());
        assert!(store.get_for_client("client-a").is_some());
        assert!(store.revoke("t1"));
        assert!(store.get("t1").unwrap().revoked);
        assert!(store.get_for_client("client-a").is_none());
        assert!(!store.revoke("missing"));
    }
}
