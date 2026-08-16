//! Source 领域类型与读写接口（§5.5 / §6）。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use url::Url;

use super::catalog::SourceId;
use crate::error::SourceReadError;

/// 规范化 HTTPS URL（source endpoint / 跳转目标）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CanonicalHttpsUrl(String);

impl CanonicalHttpsUrl {
    pub fn parse(input: &str) -> Result<Self, String> {
        let u = Url::parse(input).map_err(|_| "not an absolute URL".to_string())?;
        if u.scheme() != "https" {
            // 仅允许 loopback 的明文 http（本地开发/测试，§12.1 生产约束不变）。
            let host = u.host_str().unwrap_or_default();
            let loopback = matches!(host, "127.0.0.1" | "localhost" | "::1");
            if !(u.scheme() == "http" && loopback) {
                return Err("scheme must be https".to_string());
            }
        }
        if u.host_str().is_none() {
            return Err("URL must have a host".to_string());
        }
        Ok(CanonicalHttpsUrl(input.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn host(&self) -> Option<String> {
        Url::parse(&self.0)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
    }
}

impl std::fmt::Display for CanonicalHttpsUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Official,
    Community,
}

/// Source 能力（§5.5）。第一版 read 均为 true；`submission_target`
/// 只用于真正实现了写入 adapter 的 source（D7 第一版不提供）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCapabilities {
    pub read: bool,
    pub submission_target: bool,
}

/// 面向公开 API 的 source 摘要（§5.5：endpoint、token 等内部字段绝不外露）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceDescriptor {
    pub id: SourceId,
    pub display_name: String,
    pub kind: SourceKind,
    pub endpoint: CanonicalHttpsUrl,
    pub priority: i32,
    pub enabled: bool,
    pub capabilities: SourceCapabilities,
    pub last_successful_sync: Option<DateTime<Utc>>,
    pub last_error: Option<PublicSourceError>,
}

/// 脱敏后的 source 错误（§6.3：不返回 secret 或完整 response body）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicSourceError {
    pub code: String,
    pub message: String,
}

impl SourceDescriptor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: SourceId,
        display_name: String,
        kind: SourceKind,
        endpoint: CanonicalHttpsUrl,
        priority: i32,
        enabled: bool,
        capabilities: SourceCapabilities,
    ) -> Self {
        SourceDescriptor {
            id,
            display_name,
            kind,
            endpoint,
            priority,
            enabled,
            capabilities,
            last_successful_sync: None,
            last_error: None,
        }
    }
}

/// 拉取请求（带条件请求头，§6.2）。
#[derive(Debug, Clone, Default)]
pub struct FetchRequest {
    pub revision_hint: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// source feed 中的单个插件条目（§6.2 JSON feed）。
#[derive(Debug, Clone, Deserialize)]
pub struct RawPluginEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: Option<AuthorEntry>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub version: Option<String>,
    pub repository_url: String,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub manifest_path: Option<String>,
    #[serde(default)]
    pub instructions_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AuthorEntry {
    #[serde(default)]
    pub name: String,
}

/// 一次成功拉取的完整输入（§5.1 Source snapshot），可复现。
#[derive(Debug, Clone)]
pub struct SourceSnapshot {
    pub source_id: SourceId,
    pub revision: String,
    pub content_digest: String,
    pub items: Vec<RawPluginEntry>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub fetched_at: DateTime<Utc>,
    /// 服务端返回 304：内容未变化，保留上次快照。
    pub unchanged: bool,
}

/// 只读 source seam（§6.1 主 seam）。
#[async_trait::async_trait]
pub trait SourceReader: Send + Sync {
    fn descriptor(&self) -> &SourceDescriptor;

    async fn fetch_snapshot(
        &self,
        request: &FetchRequest,
    ) -> Result<SourceSnapshot, SourceReadError>;
}

/// 可写 source seam（D7：第一版只有 GuidanceTarget，不实现自动写入）。
#[async_trait::async_trait]
pub trait SubmissionTarget: Send + Sync {
    fn descriptor(&self) -> &SourceDescriptor;

    async fn submit(
        &self,
        request: &crate::domain::submission::Submission,
    ) -> Result<SubmissionReceipt, SubmissionWriteError>;
}

#[derive(Debug, Clone)]
pub struct SubmissionReceipt {
    pub external_reference: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SubmissionWriteError {
    #[error("target write failed: {0}")]
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_url_validation() {
        assert!(CanonicalHttpsUrl::parse("https://example.org/feed.json").is_ok());
        assert!(CanonicalHttpsUrl::parse("http://example.org/feed.json").is_err());
        assert!(CanonicalHttpsUrl::parse("not a url").is_err());
        assert!(CanonicalHttpsUrl::parse("https://example.org").is_ok());
    }
}
