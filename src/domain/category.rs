//! 分类体系（§5.4）：DSHC-Hub 维护 canonical taxonomy，source 自定义分类
//! 通过映射表转换；未知分类回退到 `other`。

use serde::{Deserialize, Serialize};

pub const FALLBACK_CATEGORY_ID: &str = "other";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    pub id: String,
    pub name_zh: String,
    pub name_en: String,
    pub sort_order: i32,
    pub enabled: bool,
}

/// 推荐的初始 canonical taxonomy（§5.4）。分类 ID 是 API 稳定值。
pub fn canonical_taxonomy() -> Vec<Category> {
    vec![
        category("agent", "智能体", "Agent", 10),
        category("developer-tools", "开发工具", "Developer Tools", 20),
        category("workflow", "工作流", "Workflow", 30),
        category("ui", "界面", "UI", 40),
        category("productivity", "效率", "Productivity", 50),
        category("integration", "集成", "Integration", 60),
        category("knowledge", "知识库", "Knowledge", 70),
        category("security", "安全", "Security", 80),
        category(FALLBACK_CATEGORY_ID, "其他", "Other", 90),
    ]
}

fn category(id: &str, name_zh: &str, name_en: &str, sort_order: i32) -> Category {
    Category {
        id: id.to_string(),
        name_zh: name_zh.to_string(),
        name_en: name_en.to_string(),
        sort_order,
        enabled: true,
    }
}

pub fn category_by_id(id: &str) -> Option<Category> {
    canonical_taxonomy().into_iter().find(|c| c.id == id)
}

/// 把 source 的分类映射为 canonical 分类：未知分类回退到 `other`（§5.4）。
/// 空输入也返回至少一个 `other`。
pub fn map_categories(ids: &[String]) -> Vec<String> {
    if ids.is_empty() {
        return vec![FALLBACK_CATEGORY_ID.to_string()];
    }
    let mut out: Vec<String> = ids
        .iter()
        .map(|id| {
            if category_by_id(id).is_some() {
                id.clone()
            } else {
                FALLBACK_CATEGORY_ID.to_string()
            }
        })
        .collect();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_unknown_to_other() {
        assert_eq!(map_categories(&[]), vec!["other"]);
        assert_eq!(
            map_categories(&["agent".into(), "nonsense".into()]),
            vec!["agent", "other"]
        );
    }

    #[test]
    fn dedups() {
        assert_eq!(map_categories(&["ui".into(), "ui".into()]), vec!["ui"]);
    }

    #[test]
    fn taxonomy_has_stable_ids() {
        let ids: Vec<_> = canonical_taxonomy().into_iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            vec![
                "agent",
                "developer-tools",
                "workflow",
                "ui",
                "productivity",
                "integration",
                "knowledge",
                "security",
                "other"
            ]
        );
    }
}
