// 工具权限策略。具体审批等待在 ToolContext 中执行，这里集中风险判断，
// 便于后续中心网关复用同一套能力模型。

use serde::{Deserialize, Serialize};

use super::PermissionMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Read,
    Normal,
    High,
}

impl Risk {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

pub fn should_confirm(mode: PermissionMode, risk: Risk) -> bool {
    match mode {
        PermissionMode::FullAuto => false,
        PermissionMode::HighRiskConfirm => risk == Risk::High,
        PermissionMode::EveryStepConfirm => risk != Risk::Read,
    }
}

pub fn max_steps(configured: u32) -> u32 {
    configured.clamp(1, super::MAX_AGENT_STEPS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_levels() {
        assert!(!should_confirm(PermissionMode::FullAuto, Risk::High));
        assert!(!should_confirm(PermissionMode::HighRiskConfirm, Risk::Normal));
        assert!(should_confirm(PermissionMode::HighRiskConfirm, Risk::High));
        assert!(should_confirm(PermissionMode::EveryStepConfirm, Risk::Normal));
        assert!(!should_confirm(PermissionMode::EveryStepConfirm, Risk::Read));
    }

    #[test]
    fn step_limit_is_bounded() {
        assert_eq!(max_steps(0), 1);
        assert_eq!(max_steps(999), super::super::MAX_AGENT_STEPS);
    }
}
