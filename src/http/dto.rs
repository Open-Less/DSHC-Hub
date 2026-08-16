//! API DTO（§8.2 / §8.3 示例契约）。DTO 是只读视图，永不携带
//! 内部 token、source endpoint、数据库键（§8.2 详情接口约束）。

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::domain::catalog::InstallHint;
use crate::domain::catalog::{CatalogItem, CatalogItemStatus, InstallMode};
use crate::domain::category::Category;
use crate::domain::source::{PublicSourceError, SourceDescriptor, SourceKind};
use crate::domain::submission::{GithubMeta, Submission, SubmissionStatus};

#[derive(Debug, Clone, Serialize)]
pub struct CategoryRefDto {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CategoryDto {
    pub id: String,
    pub name: String,
    pub name_en: String,
    pub sort_order: i32,
    pub enabled: bool,
}

impl From<&Category> for CategoryDto {
    fn from(c: &Category) -> Self {
        CategoryDto {
            id: c.id.clone(),
            name: c.name_zh.clone(),
            name_en: c.name_en.clone(),
            sort_order: c.sort_order,
            enabled: c.enabled,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthorDto {
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    pub install_mode: InstallMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions_url: Option<String>,
}

impl From<&InstallHint> for InstallDto {
    fn from(h: &InstallHint) -> Self {
        InstallDto {
            package_name: h.package_name.clone(),
            manifest_path: h.manifest_path.clone(),
            install_mode: h.install_mode,
            verified_at: h.verified_at,
            instructions_url: h.instructions_url.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProvenanceDto {
    pub source_id: String,
    pub revision: String,
    pub synced_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginListItemDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub author: AuthorDto,
    pub categories: Vec<CategoryRefDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub repository_url: String,
    pub source_ids: Vec<String>,
    pub install: InstallDto,
    pub indexed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginDetailDto {
    #[serde(flatten)]
    pub list: PluginListItemDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// GitHub 默认分支（§8.2 详情返回，投稿验证时采集）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_updated_at: Option<DateTime<Utc>>,
    pub provenance: Vec<ProvenanceDto>,
    pub status: CatalogItemStatus,
    pub catalog_version: String,
    /// 受限的 source diagnostics 摘要（§8.2）。
    pub diagnostics: Vec<DiagnosticDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticDto {
    pub code: String,
    pub message: String,
    pub severity: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageMetaDto {
    pub limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogMetaDto {
    pub catalog_version: String,
    pub generated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageDto<T> {
    pub data: Vec<T>,
    pub page: PageMetaDto,
    pub meta: CatalogMetaDto,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceDto {
    pub id: String,
    pub display_name: String,
    pub kind: SourceKind,
    pub priority: i32,
    pub capabilities: CapabilitiesDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_successful_sync: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<PublicSourceError>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CapabilitiesDto {
    pub read: bool,
    pub submission_target: bool,
}

impl From<&SourceDescriptor> for SourceDto {
    fn from(s: &SourceDescriptor) -> Self {
        SourceDto {
            id: s.id.as_str().to_string(),
            display_name: s.display_name.clone(),
            kind: s.kind,
            priority: s.priority,
            capabilities: CapabilitiesDto {
                read: s.capabilities.read,
                submission_target: s.capabilities.submission_target,
            },
            last_successful_sync: s.last_successful_sync,
            last_error: s.last_error.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VersionDto {
    pub catalog_version: String,
    pub generated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubmissionDto {
    pub id: String,
    pub repository_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub categories: Vec<String>,
    pub target_source_id: String,
    pub status: SubmissionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_meta: Option<GithubMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallDto>,
    pub diagnostics: Vec<DiagnosticDto>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<&Submission> for SubmissionDto {
    fn from(s: &Submission) -> Self {
        SubmissionDto {
            id: s.id.as_str().to_string(),
            repository_url: s.repository_url.clone(),
            name: s.name.clone(),
            description: s.description.clone(),
            categories: s.categories.clone(),
            target_source_id: s.target_source_id.as_str().to_string(),
            status: s.status,
            github_meta: s.github_meta.clone(),
            install: s.install_hint.as_ref().map(InstallDto::from),
            diagnostics: s
                .diagnostics
                .iter()
                .map(|d| DiagnosticDto {
                    code: d.code.clone(),
                    message: d.message.clone(),
                    severity: d.severity.clone(),
                })
                .collect(),
            created_at: s.created_at,
            updated_at: s.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SubmissionReceiptDto {
    pub submission: SubmissionDto,
    pub status: SubmissionStatus,
    pub duplicate: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubmissionTargetDto {
    pub source_id: String,
    pub display_name: String,
    pub url: String,
    pub template_kind: String,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForwardDto {
    pub target_source_id: String,
    pub target_url: String,
    pub content: String,
    pub content_kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthUserDto {
    pub login: String,
    pub id: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthSessionDto {
    pub token: String,
    pub user: AuthUserDto,
}

#[derive(Debug, Clone, Serialize)]
pub struct HealthDto {
    pub status: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadyDto {
    pub status: &'static str,
    pub database: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_publish_at: Option<DateTime<Utc>>,
}

/// 构建插件列表项 DTO（taxonomy 用于分类显示名）。
pub fn to_list_item(item: &CatalogItem, taxonomy: &[Category]) -> PluginListItemDto {
    PluginListItemDto {
        id: item.id.as_str().to_string(),
        name: item.name.clone(),
        description: item.description.clone(),
        author: AuthorDto {
            name: item.author.name.clone(),
        },
        categories: item
            .categories
            .iter()
            .map(|cid| {
                let name = taxonomy
                    .iter()
                    .find(|c| &c.id == cid)
                    .map(|c| c.name_zh.clone())
                    .unwrap_or_else(|| cid.clone());
                CategoryRefDto {
                    id: cid.clone(),
                    name,
                }
            })
            .collect(),
        version: item.version.clone(),
        repository_url: item.repository_url.as_str().to_string(),
        source_ids: item
            .source_ids
            .iter()
            .map(|s| s.as_str().to_string())
            .collect(),
        install: InstallDto::from(&item.install),
        indexed_at: item.indexed_at,
    }
}

/// 插件详情 DTO：provenance + 受限 diagnostics（§8.2）。
pub fn to_detail(item: &CatalogItem, taxonomy: &[Category]) -> PluginDetailDto {
    PluginDetailDto {
        list: to_list_item(item, taxonomy),
        license: item.license.clone(),
        default_branch: item.default_branch.clone(),
        repository_updated_at: item.repository_updated_at,
        provenance: item
            .provenance
            .iter()
            .map(|p| ProvenanceDto {
                source_id: p.source_id.as_str().to_string(),
                revision: p.revision.clone(),
                synced_at: p.synced_at,
            })
            .collect(),
        status: item.status,
        catalog_version: item.catalog_version.as_str().to_string(),
        diagnostics: item
            .provenance
            .iter()
            .flat_map(|p| {
                p.field_sources.iter().map(|(field, from)| DiagnosticDto {
                    code: "field_source".into(),
                    message: format!("field '{field}' sourced from '{from}'"),
                    severity: "info".into(),
                })
            })
            .collect(),
    }
}
