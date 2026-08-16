//! 内部错误分类（§12 安全约束：错误信息永不携带 secret、Authorization header
//! 或完整 response body）。

use crate::domain::submission::SubmissionId;

/// GitHub 仓库 URL 规范化错误（§5.2）。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UrlError {
    #[error("must be an absolute URL")]
    RelativeUrl,
    #[error("only https://github.com/<owner>/<repo> URLs are accepted")]
    NotGithub,
    #[error("scheme must be https")]
    InvalidScheme,
    #[error("URL must not contain credentials")]
    HasUserInfo,
    #[error("URL must not contain a port")]
    InvalidPort,
    #[error("path must be exactly /<owner>/<repo>")]
    InvalidPath,
    #[error("owner must not be empty")]
    EmptyOwner,
    #[error("repository name must not be empty")]
    EmptyRepo,
    #[error("owner or repository name contains forbidden characters")]
    ControlCharacters,
    #[error("owner or repository name is too long")]
    TooLong,
}

/// 存储层错误（§10.2）。
#[derive(Debug, thiserror::Error)]
pub enum RepositoryError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid operation: {0}")]
    Invalid(String),
    #[error("internal repository error: {0}")]
    Internal(String),
}

/// Source 读取错误（§6.3 第 8 条：不返回 secret 或完整 response body）。
#[derive(Debug, thiserror::Error)]
pub enum SourceReadError {
    #[error("network error: {0}")]
    Network(String),
    #[error("source returned HTTP {status}")]
    Http {
        status: u16,
        /// 429 响应的 Retry-After（秒），用于有上限退避（§6.3）。
        retry_after: Option<u64>,
    },
    #[error("source request timed out")]
    Timeout,
    #[error("response body exceeds the configured limit")]
    TooLarge,
    #[error("feed schema error: {0}")]
    Schema(String),
    #[error("feed decode error: {0}")]
    Decode(String),
    #[error("redirect limit exceeded")]
    Redirect,
    #[error("endpoint host is not allowed: {0}")]
    InvalidHost(String),
}

/// 目录查询错误（§10.1）。
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("not found")]
    NotFound,
    #[error("invalid query: {0}")]
    Invalid(String),
    #[error("internal error: {0}")]
    Internal(String),
}

/// 投稿错误（§8.3 / §9）。
#[derive(Debug, thiserror::Error)]
pub enum SubmissionError {
    #[error("invalid submission: {message}")]
    Invalid { code: String, message: String },
    #[error("a submission for this repository already exists: {existing_id}")]
    Duplicate { existing_id: SubmissionId },
    #[error("submission not found")]
    NotFound,
    #[error("forbidden")]
    Forbidden,
    #[error("internal error: {0}")]
    Internal(String),
}

impl SubmissionError {
    pub fn invalid(code: impl Into<String>, message: impl Into<String>) -> Self {
        SubmissionError::Invalid {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// GitHub adapter 错误（§12.1：token 永不进入日志或错误信息）。
#[derive(Debug, thiserror::Error)]
pub enum GithubError {
    #[error("repository not found")]
    NotFound,
    #[error("repository access forbidden")]
    Forbidden,
    #[error("GitHub API unauthorized")]
    Unauthorized,
    #[error("GitHub API rate limited")]
    RateLimited,
    #[error("network error: {0}")]
    Network(String),
    #[error("GitHub response decode error: {0}")]
    Decode(String),
    #[error("GitHub API internal error")]
    Internal,
}

/// GitHub OAuth 流程错误（D3）。
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("GitHub OAuth is not configured on this server")]
    NotConfigured,
    #[error("OAuth state mismatch")]
    StateMismatch,
    #[error("OAuth token exchange failed: {0}")]
    Exchange(String),
    #[error("OAuth network error: {0}")]
    Network(String),
}

/// 配置加载错误。
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid configuration: {0}")]
    Invalid(String),
    #[error("source config file error: {0}")]
    SourceFile(String),
}
