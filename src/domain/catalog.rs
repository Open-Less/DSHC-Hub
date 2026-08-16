//! Catalog 领域类型（§5.3 / §5.5 / §7.3）。

use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::identity::{CanonicalGithubUrl, PluginIdentity};

/// 公开目录项 ID：`plg_` + identity digest 前 16 位十六进制。
/// 只是索引和公开 ID 的方便表示（§5.2），唯一约束建立在三元组本身。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CatalogItemId(String);

impl CatalogItemId {
    pub fn from_identity_digest(digest: &str) -> Self {
        CatalogItemId(format!("plg_{}", &digest[..digest.len().min(16)]))
    }

    /// 存储层重建（PostgreSQL 读取时）。
    pub fn new_public(id: impl Into<String>) -> Self {
        CatalogItemId(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 从公开 ID 还原用于查找的 digest 前缀（`plg_` 后的部分）。
    pub fn digest_prefix(&self) -> &str {
        &self.0[4..]
    }
}

impl fmt::Display for CatalogItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceId(String);

impl SourceId {
    pub fn new(id: impl Into<String>) -> Self {
        SourceId(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl PartialEq<str> for SourceId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

/// 一次成功发布的全局目录版本（§5.1），用于缓存和增量刷新。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CatalogVersion(String);

impl CatalogVersion {
    pub fn new(v: impl Into<String>) -> Self {
        CatalogVersion(v.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CatalogVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 条目来源记录（§5.1 Provenance）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvenanceEntry {
    pub source_id: SourceId,
    pub revision: String,
    pub synced_at: DateTime<Utc>,
    /// 字段级胜出记录：field -> source_id（§7.2 第 6 条）。
    #[serde(default)]
    pub field_sources: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    pub name: String,
}

/// 安装模式（D5）。只描述结构化安装规格，绝不包含可执行命令字符串（§5.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallMode {
    Auto,
    Manual,
}

/// 结构化安装规格（§5.3）。字段必须由 manifest parser 生成，
/// 客户端依据结构化字段构造 `dsh plugin` 命令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallHint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    pub install_mode: InstallMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions_url: Option<String>,
}

impl InstallHint {
    pub fn manual() -> Self {
        InstallHint {
            package_name: None,
            manifest_path: None,
            install_mode: InstallMode::Manual,
            verified_at: None,
            instructions_url: None,
        }
    }

    /// 高优先级 source 的 install 字段为空时，可回填低优先级 source 的非空字段
    /// （§7.2 第 6 条）；仅当没有已验证信息时才允许回填，避免静默选择
    /// 不确定的安装信息（§7.1）。
    pub fn fill_from(&mut self, other: &InstallHint) {
        // 复核修复：只有 verified_at 非空的 Auto 才是已验证信息（§7.1
        // 不能静默选择不确定的安装信息）。
        if self.install_mode == InstallMode::Manual
            && other.install_mode == InstallMode::Auto
            && other.verified_at.is_some()
            && self.package_name.is_none()
        {
            self.package_name = other.package_name.clone();
            self.manifest_path = other.manifest_path.clone();
            self.verified_at = other.verified_at;
            self.install_mode = InstallMode::Auto;
        }
        if self.instructions_url.is_none() {
            self.instructions_url = other.instructions_url.clone();
        }
    }
}

/// 目录项状态（§5.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogItemStatus {
    /// 内部候选（source snapshot 中的未发布项）。
    Pending,
    Published,
    Hidden,
    Rejected,
}

/// 聚合后向 DSHC 分发的插件条目（§5.3）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogItem {
    pub id: CatalogItemId,
    pub identity: PluginIdentity,
    pub name: String,
    pub description: String,
    pub author: Author,
    pub categories: Vec<String>,
    /// 校验后的 SemVer（允许缺失，§5.3）。
    pub version: Option<String>,
    /// 原始版本字符串，与 `version` 分开保存。
    pub raw_version: Option<String>,
    pub repository_url: CanonicalGithubUrl,
    pub source_ids: Vec<SourceId>,
    pub provenance: Vec<ProvenanceEntry>,
    pub install: InstallHint,
    pub license: Option<String>,
    /// GitHub 默认分支（投稿验证时采集，§8.2 详情返回）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    pub repository_updated_at: Option<DateTime<Utc>>,
    pub indexed_at: DateTime<Utc>,
    pub catalog_version: CatalogVersion,
    pub status: CatalogItemStatus,
}

impl CatalogItem {
    pub fn from_identity(identity: PluginIdentity) -> Self {
        let id = CatalogItemId::from_identity_digest(identity.identity_key());
        let repository_url = identity.repository_url().clone();
        CatalogItem {
            id,
            identity,
            name: String::new(),
            description: String::new(),
            author: Author {
                name: String::new(),
            },
            categories: vec![crate::domain::category::FALLBACK_CATEGORY_ID.to_string()],
            version: None,
            raw_version: None,
            repository_url,
            source_ids: vec![],
            provenance: vec![],
            install: InstallHint::manual(),
            license: None,
            default_branch: None,
            repository_updated_at: None,
            indexed_at: Utc::now(),
            catalog_version: CatalogVersion("".to_string()),
            status: CatalogItemStatus::Pending,
        }
    }
}

/// 跨 source 合并冲突记录（§7.2 第 7 条：写入 sync diagnostics 供维护者处理）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeConflict {
    pub identity_key: String,
    pub field: String,
    pub message: String,
}

/// 排序方式（§7.3）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    #[default]
    Featured,
    Relevance,
    Updated,
    Name,
}

/// 查询参数（§8.2）。
#[derive(Debug, Clone, Default)]
pub struct CatalogQuery {
    pub q: Option<String>,
    pub categories: Vec<String>,
    pub sources: Vec<String>,
    pub sort: SortOrder,
    pub limit: usize,
    pub cursor: Option<String>,
}

/// 分页结果。
#[derive(Debug, Clone)]
pub struct CatalogPage {
    pub items: Vec<CatalogItem>,
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_id_from_digest() {
        let id = CatalogItemId::from_identity_digest("abcdef0123456789deadbeef");
        assert_eq!(id.as_str(), "plg_abcdef0123456789");
        assert_eq!(id.digest_prefix(), "abcdef0123456789");
    }

    #[test]
    fn install_hint_fill_only_verified_auto() {
        let mut winner = InstallHint::manual();
        let lower = InstallHint {
            package_name: Some("pkg".into()),
            manifest_path: Some("package.json".into()),
            install_mode: InstallMode::Auto,
            verified_at: Some(Utc::now()),
            instructions_url: None,
        };
        winner.fill_from(&lower);
        assert_eq!(winner.install_mode, InstallMode::Auto);
        assert_eq!(winner.package_name.as_deref(), Some("pkg"));

        // 已 Auto 的不被覆盖。
        let lower2 = InstallHint {
            package_name: Some("other".into()),
            ..lower
        };
        winner.fill_from(&lower2);
        assert_eq!(winner.package_name.as_deref(), Some("pkg"));

        // Manual 且无 verified_at 的不会把 winner 从 Manual 提升为 Auto。
        let mut w2 = InstallHint::manual();
        let unverified = InstallHint {
            package_name: Some("x".into()),
            manifest_path: Some("m.json".into()),
            install_mode: InstallMode::Manual,
            verified_at: None,
            instructions_url: None,
        };
        w2.fill_from(&unverified);
        assert_eq!(w2.install_mode, InstallMode::Manual);
        assert!(w2.package_name.is_none());
    }
}
