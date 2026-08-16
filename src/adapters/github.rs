//! GitHub adapter（§12.1）：公开仓库元数据、raw 文件、OAuth（D3）。
//! token 只在 server adapter 中使用，日志中永不出现。

use std::sync::Arc;

use futures::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, USER_AGENT};

use crate::application::github_gateway::GithubGateway;
use crate::domain::submission::GithubMeta;
use crate::error::{GithubError, OAuthError};
use crate::observability::Metrics;

const USER_AGENT_VALUE: &str = "dshc-hub/0.1";

#[derive(Debug, Clone)]
pub struct GithubClient {
    api_base: String,
    raw_base: String,
    oauth_base: String,
    token: Option<String>,
    client: reqwest::Client,
    metrics: Arc<Metrics>,
    max_manifest_bytes: usize,
}

impl GithubClient {
    /// `api_base` / `raw_base` / `oauth_base` 可覆盖（测试用）。
    /// `max_manifest_bytes`：raw 文件下载上限（安全审查 S3）。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        token: Option<String>,
        metrics: Arc<Metrics>,
        api_base: Option<String>,
        raw_base: Option<String>,
        oauth_base: Option<String>,
        max_manifest_bytes: usize,
    ) -> Result<Self, GithubError> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| GithubError::Network(e.to_string()))?;
        Ok(GithubClient {
            api_base: api_base.unwrap_or_else(|| "https://api.github.com".to_string()),
            raw_base: raw_base.unwrap_or_else(|| "https://raw.githubusercontent.com".to_string()),
            oauth_base: unwrap_or_default(oauth_base, "https://github.com"),
            token,
            client,
            metrics,
            max_manifest_bytes,
        })
    }

    fn authorized(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut b = builder.header(USER_AGENT, USER_AGENT_VALUE);
        if let Some(token) = &self.token {
            b = b.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        b
    }

    fn map_api_error(status: reqwest::StatusCode) -> GithubError {
        match status {
            reqwest::StatusCode::NOT_FOUND => GithubError::NotFound,
            reqwest::StatusCode::FORBIDDEN => GithubError::Forbidden,
            reqwest::StatusCode::UNAUTHORIZED => GithubError::Unauthorized,
            reqwest::StatusCode::TOO_MANY_REQUESTS => GithubError::RateLimited,
            _ => GithubError::Internal,
        }
    }
}

fn unwrap_or_default(v: Option<String>, default: &str) -> String {
    v.filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

#[async_trait::async_trait]
impl GithubGateway for GithubClient {
    async fn repo_metadata(&self, owner: &str, repo: &str) -> Result<GithubMeta, GithubError> {
        let url = format!("{}/repos/{owner}/{repo}", self.api_base);
        let response = self
            .authorized(self.client.get(&url))
            .send()
            .await
            .map_err(|e| GithubError::Network(truncate(&e.to_string())))?;

        // 速率限制监控（§13 github_rate_limit_remaining）。
        if let Some(v) = response
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok())
        {
            self.metrics.github_rate_limit("repos", v);
        }

        if !response.status().is_success() {
            return Err(Self::map_api_error(response.status()));
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|e| GithubError::Decode(truncate(&e.to_string())))?;

        Ok(GithubMeta {
            full_name: value
                .get("full_name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            default_branch: value
                .get("default_branch")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            license: value
                .get("license")
                .and_then(|v| v.get("spdx_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            archived: value
                .get("archived")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            description: value
                .get("description")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            updated_at: value
                .get("updated_at")
                .and_then(|v| v.as_str())
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc)),
            html_url: value
                .get("html_url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        })
    }

    async fn raw_file(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, GithubError> {
        let url = format!(
            "{raw_base}/{owner}/{repo}/{branch}/{path}",
            raw_base = self.raw_base
        );
        let response = self
            .authorized(self.client.get(&url))
            .send()
            .await
            .map_err(|e| GithubError::Network(truncate(&e.to_string())))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(Self::map_api_error(response.status()));
        }
        // 安全审查 S3：raw 文件流式读取并强制上限（攻击者仓库可放超大 manifest）。
        if let Some(len) = response.content_length() {
            if len > self.max_manifest_bytes as u64 {
                return Err(GithubError::Network(format!(
                    "manifest too large ({} bytes, limit {})",
                    len, self.max_manifest_bytes
                )));
            }
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while bytes.len() <= self.max_manifest_bytes {
            match stream.next().await {
                Some(Ok(chunk)) => bytes.extend_from_slice(&chunk),
                Some(Err(e)) => return Err(GithubError::Network(truncate(&e.to_string()))),
                None => break,
            }
        }
        if bytes.len() > self.max_manifest_bytes {
            return Err(GithubError::Network(format!(
                "manifest too large, limit {}",
                self.max_manifest_bytes
            )));
        }
        Ok(Some(bytes))
    }
}

impl GithubClient {
    /// OAuth authorize 跳转 URL（D3）。state 由调用方生成并验证。
    pub fn oauth_authorize_url(&self, client_id: &str, state: &str) -> String {
        format!(
            "{}/login/oauth/authorize?client_id={}&scope=read:user&state={}",
            self.oauth_base, client_id, state
        )
    }

    /// 用 code 换 access token（接受 JSON 响应）。
    pub async fn exchange_code(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
    ) -> Result<String, OAuthError> {
        let response = self
            .client
            .post(format!("{}/login/oauth/access_token", self.oauth_base))
            .header(ACCEPT, "application/json")
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("code", code),
            ])
            .send()
            .await
            .map_err(|e| OAuthError::Network(truncate(&e.to_string())))?;
        if !response.status().is_success() {
            return Err(OAuthError::Exchange(format!(
                "HTTP {}",
                response.status().as_u16()
            )));
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|e| OAuthError::Exchange(truncate(&e.to_string())))?;
        if let Some(error) = value.get("error").and_then(|v| v.as_str()) {
            return Err(OAuthError::Exchange(format!("oauth error: {error}")));
        }
        value
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| OAuthError::Exchange("no access_token in response".into()))
    }

    /// 用 access token 取 GitHub 用户身份（token 只用于身份确认，§12.3）。
    pub async fn oauth_user(&self, access_token: &str) -> Result<OAuthUser, OAuthError> {
        let response = self
            .client
            .get(format!("{}/user", self.api_base))
            .header(USER_AGENT, USER_AGENT_VALUE)
            .header(AUTHORIZATION, format!("Bearer {access_token}"))
            .send()
            .await
            .map_err(|e| OAuthError::Network(truncate(&e.to_string())))?;
        if !response.status().is_success() {
            return Err(OAuthError::Exchange(format!(
                "HTTP {}",
                response.status().as_u16()
            )));
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|e| OAuthError::Exchange(truncate(&e.to_string())))?;
        let login = value
            .get("login")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OAuthError::Exchange("no login in response".into()))?;
        Ok(OAuthUser {
            login: login.to_string(),
            id: value.get("id").and_then(|v| v.as_u64()).unwrap_or_default(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct OAuthUser {
    pub login: String,
    pub id: u64,
}

fn truncate(s: &str) -> String {
    s.chars().take(160).collect()
}
