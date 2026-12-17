//! UIA 元素级寻址：树、查找、调用、设值。
//!
//! 平台中立的类型与分派放在本文件，Windows 实现在 `windows_uia.rs`。
//! 设计约束：
//! - 元素句柄用「窗口 + 子节点索引路径」表达，不用裸指针，也不依赖 RuntimeId 的
//!   未公开布局；路径失效时明确返回 `stale`，由模型重新 `rb_ui_tree`；
//! - 每次 UIA 调用都在独立线程里做 COM 初始化，并带超时；COM 对象绝不跨线程；
//! - 提权窗口/受保护进程会返回 `denied`，不静默降级到像素；
//! - L2 Seat 是另一会话的桌面，控制器进程无法跨会话读取 UIA，必须显式报错。

use serde::{Deserialize, Serialize};

/// UIA 调用的默认超时：卡死的应用不能把工具调用拖住。
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// 单次返回的最大节点数，防止大树打爆上下文。
pub const MAX_NODES: u32 = 400;
pub const MAX_DEPTH: u32 = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub visible: bool,
    pub minimized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementNode {
    /// 子节点索引路径（从窗口根元素开始的 0 基下标）。
    pub path: Vec<u32>,
    /// 可读角色名，如 button / edit / document。
    pub role: String,
    pub name: String,
    #[serde(default)]
    pub automation_id: String,
    #[serde(default)]
    pub class_name: String,
    /// 屏幕坐标 [left, top, right, bottom]。
    pub bounds: [i32; 4],
    pub enabled: bool,
    pub offscreen: bool,
    pub depth: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiaTree {
    pub hwnd: u64,
    pub pid: u32,
    pub nodes: Vec<ElementNode>,
    pub truncated: bool,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindQuery {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub automation_id: Option<String>,
    #[serde(default)]
    pub name_contains: bool,
}

impl FindQuery {
    pub fn matches(&self, node: &ElementNode) -> bool {
        if let Some(role) = &self.role
            && !role.eq_ignore_ascii_case(&node.role)
        {
            return false;
        }
        if let Some(id) = &self.automation_id
            && id != &node.automation_id
        {
            return false;
        }
        if let Some(name) = &self.name {
            if self.name_contains {
                if !node.name.to_lowercase().contains(&name.to_lowercase()) {
                    return false;
                }
            } else if &node.name != name {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaError {
    /// 非 Windows 构建。
    Unsupported(String),
    /// 调用超时（应用无响应或 UI 线程被占用）。
    Timeout { ms: u64 },
    /// 元素已失效（窗口重建、控件销毁、路径变化）。
    Stale(String),
    /// 无权限（提权窗口/UIPI）。
    Denied(String),
    Failed(String),
}

impl UiaError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "uia_unsupported",
            Self::Timeout { .. } => "uia_timeout",
            Self::Stale(_) => "uia_stale",
            Self::Denied(_) => "uia_denied",
            Self::Failed(_) => "uia_failed",
        }
    }

    pub fn guidance(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "该平台或该目标不支持 UIA；请改用截图坐标或切换执行面。",
            Self::Timeout { .. } => "目标应用无响应；请稍后重试，或改用截图 + 坐标方式。",
            Self::Stale(_) => "元素已失效；请重新调用 rb_ui_tree / rb_ui_find 获取新句柄。",
            Self::Denied(_) => "目标窗口属于提权进程或受保护界面，无法自动化；请改由人处理。",
            Self::Failed(_) => "UIA 调用失败；可重试一次，仍失败则改用截图坐标。",
        }
    }
}

impl std::fmt::Display for UiaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = match self {
            Self::Unsupported(m) | Self::Stale(m) | Self::Denied(m) | Self::Failed(m) => m.clone(),
            Self::Timeout { ms } => format!("UIA 调用超过 {ms}ms 未返回"),
        };
        write!(f, "{}: {detail}（{}）", self.code(), self.guidance())
    }
}

/// 控件类型 id → 可读角色。未收录的返回 `uia_<id>`，不猜。
pub fn role_name(control_type: i32) -> String {
    let name = match control_type {
        50000 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "hyperlink",
        50006 => "image",
        50007 => "listitem",
        50008 => "list",
        50009 => "menu",
        50010 => "menubar",
        50011 => "menuitem",
        50012 => "progressbar",
        50013 => "radiobutton",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinner",
        50017 => "statusbar",
        50018 => "tab",
        50019 => "tabitem",
        50020 => "text",
        50021 => "toolbar",
        50022 => "tooltip",
        50023 => "tree",
        50024 => "treeitem",
        50025 => "custom",
        50026 => "group",
        50027 => "thumb",
        50028 => "datagrid",
        50029 => "dataitem",
        50030 => "document",
        50031 => "splitbutton",
        50032 => "window",
        50033 => "pane",
        50034 => "header",
        50035 => "headeritem",
        50036 => "table",
        50037 => "titlebar",
        50038 => "separator",
        50039 => "semanticzoom",
        50040 => "appbar",
        _ => return format!("uia_{control_type}"),
    };
    name.to_string()
}

/// 把窗口 + 路径编码成句柄 meta；集中在一处，避免各处字段名漂移。
pub fn element_meta(hwnd: u64, pid: u32, node: &ElementNode) -> serde_json::Value {
    serde_json::json!({
        "hwnd": hwnd,
        "pid": pid,
        "path": node.path,
        "role": node.role,
        "name": node.name,
        "automation_id": node.automation_id,
    })
}

/// 从句柄 meta 还原窗口与路径；字段缺失视为格式错误。
pub fn meta_to_locator(meta: &serde_json::Value) -> Result<(u64, Vec<u32>), UiaError> {
    let hwnd = meta
        .get("hwnd")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| UiaError::Stale("句柄缺少 hwnd".into()))?;
    let path = meta
        .get("path")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n as u32))
                .collect::<Vec<u32>>()
        })
        .ok_or_else(|| UiaError::Stale("句柄缺少元素路径".into()))?;
    Ok((hwnd, path))
}

#[cfg(windows)]
mod imp {
    pub use super::super::windows_uia::*;
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    const DETAIL: &str = "UIA 只在 Windows 构建中可用";

    pub fn list_windows() -> Result<Vec<WindowInfo>, UiaError> {
        Err(UiaError::Unsupported(DETAIL.into()))
    }

    pub fn tree(_hwnd: u64, _max_depth: u32, _max_nodes: u32, _timeout_ms: u64) -> Result<UiaTree, UiaError> {
        Err(UiaError::Unsupported(DETAIL.into()))
    }

    pub fn find(
        _hwnd: u64,
        _query: &FindQuery,
        _max_depth: u32,
        _limit: usize,
        _timeout_ms: u64,
    ) -> Result<Vec<ElementNode>, UiaError> {
        Err(UiaError::Unsupported(DETAIL.into()))
    }

    pub fn invoke(_hwnd: u64, _path: &[u32], _timeout_ms: u64) -> Result<(), UiaError> {
        Err(UiaError::Unsupported(DETAIL.into()))
    }

    pub fn set_value(_hwnd: u64, _path: &[u32], _text: &str, _timeout_ms: u64) -> Result<(), UiaError> {
        Err(UiaError::Unsupported(DETAIL.into()))
    }
}

pub use imp::{find, invoke, list_windows, set_value, tree};

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, name: &str, aid: &str) -> ElementNode {
        ElementNode {
            path: vec![0, 1],
            role: role.into(),
            name: name.into(),
            automation_id: aid.into(),
            class_name: "Edit".into(),
            bounds: [0, 0, 100, 20],
            enabled: true,
            offscreen: false,
            depth: 2,
        }
    }

    #[test]
    fn role_names_cover_common_controls() {
        assert_eq!(role_name(50000), "button");
        assert_eq!(role_name(50004), "edit");
        assert_eq!(role_name(50030), "document");
        assert_eq!(role_name(59999), "uia_59999");
    }

    #[test]
    fn find_query_matches_exact_and_contains() {
        let n = node("button", "Save as…", "save");
        let exact = FindQuery {
            role: Some("button".into()),
            name: Some("Save as…".into()),
            ..Default::default()
        };
        assert!(exact.matches(&n));

        let contains = FindQuery {
            name: Some("save".into()),
            name_contains: true,
            ..Default::default()
        };
        assert!(contains.matches(&n));

        let wrong_role = FindQuery {
            role: Some("edit".into()),
            ..Default::default()
        };
        assert!(!wrong_role.matches(&n));

        let by_id = FindQuery {
            automation_id: Some("save".into()),
            ..Default::default()
        };
        assert!(by_id.matches(&n));
    }

    #[test]
    fn element_meta_roundtrip() {
        let n = node("edit", "用户名", "user");
        let meta = element_meta(42, 7, &n);
        let (hwnd, path) = meta_to_locator(&meta).unwrap();
        assert_eq!(hwnd, 42);
        assert_eq!(path, vec![0, 1]);
    }

    #[test]
    fn locator_missing_fields_is_stale() {
        let err = meta_to_locator(&serde_json::json!({"hwnd": 1})).unwrap_err();
        assert_eq!(err.code(), "uia_stale");
    }

    #[test]
    fn errors_have_actionable_guidance() {
        let timeout = UiaError::Timeout { ms: 5000 };
        assert!(timeout.to_string().contains("rb_ui_tree") == false);
        let stale = UiaError::Stale("x".into());
        assert!(stale.to_string().contains("rb_ui_tree"));
        let denied = UiaError::Denied("x".into());
        assert!(denied.to_string().contains("提权"));
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_backend_is_explicitly_unsupported() {
        assert_eq!(list_windows().unwrap_err().code(), "uia_unsupported");
        assert_eq!(tree(1, 2, 10, 100).unwrap_err().code(), "uia_unsupported");
        assert_eq!(
            find(1, &FindQuery::default(), 2, 10, 100).unwrap_err().code(),
            "uia_unsupported"
        );
        assert_eq!(invoke(1, &[0], 100).unwrap_err().code(), "uia_unsupported");
        assert_eq!(set_value(1, &[0], "x", 100).unwrap_err().code(), "uia_unsupported");
    }
}
