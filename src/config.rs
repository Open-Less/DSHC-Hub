//! 配置加载（§15）。生产 secret 由平台 secret manager 注入，不进入仓库和镜像层。
//! 环境变量命名见文档 §15；source 注册只来自 `sources.toml`，不来自用户请求。

use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::domain::catalog::SourceId;
use crate::domain::source::{CanonicalHttpsUrl, SourceCapabilities, SourceDescriptor, SourceKind};
use crate::error::ConfigError;

#[derive(Debug, Clone)]
pub struct Config {
    pub http_bind: String,
    pub database_url: Option<String>,
    pub public_base_url: String,
    pub cors_origins: Vec<String>,
    pub source_config: PathBuf,
    pub github_token: Option<String>,
    pub admin_token: Option<String>,
    pub github_oauth_client_id: Option<String>,
    pub github_oauth_client_secret: Option<String>,
    pub session_ttl: Duration,
    pub submission_rate_limit: RateLimitConfig,
    pub max_source_body_bytes: usize,
    pub fetch_timeout: Duration,
    pub max_redirects: usize,
    pub max_manifest_bytes: usize,
    pub sources: Vec<SourceConfig>,
}

#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub window_seconds: u64,
    pub max_requests: u32,
}

/// `sources.toml` 中的单个 source 注册。
#[derive(Debug, Clone, Deserialize)]
pub struct SourceConfig {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub kind: String,
    pub endpoint: String,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 可选第三方 source 投稿引导配置（D7 GuidanceTarget）。
    #[serde(default)]
    pub guidance: Option<GuidanceConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GuidanceConfig {
    pub url: String,
    #[serde(default = "default_template_kind")]
    pub template_kind: String,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_priority() -> i32 {
    0
}

fn default_template_kind() -> String {
    "markdown".to_string()
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

impl Config {
    /// 从环境变量 + `sources.toml` 加载配置（§15 的变量名）。
    pub fn load() -> Result<Self, ConfigError> {
        let source_config = PathBuf::from(env_or("DSHC_HUB_SOURCE_CONFIG", "sources.toml"));

        let cors_origins: Vec<String> = env::var("DSHC_HUB_CORS_ORIGINS")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let rate_limit = RateLimitConfig {
            window_seconds: env::var("DSHC_HUB_SUBMISSION_RATE_WINDOW")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
            max_requests: env::var("DSHC_HUB_SUBMISSION_RATE_MAX")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10),
        };

        let cfg = Config {
            http_bind: env_or("DSHC_HUB_HTTP_BIND", "0.0.0.0:8080"),
            database_url: env::var("DSHC_HUB_DATABASE_URL")
                .ok()
                .filter(|s| !s.is_empty()),
            public_base_url: env_or("DSHC_HUB_PUBLIC_BASE_URL", "http://127.0.0.1:8080"),
            cors_origins,
            source_config,
            github_token: env::var("DSHC_HUB_GITHUB_TOKEN")
                .ok()
                .filter(|s| !s.is_empty()),
            admin_token: env::var("DSHC_HUB_ADMIN_TOKEN")
                .ok()
                .filter(|s| !s.is_empty()),
            github_oauth_client_id: env::var("DSHC_HUB_GITHUB_OAUTH_CLIENT_ID")
                .ok()
                .filter(|s| !s.is_empty()),
            github_oauth_client_secret: env::var("DSHC_HUB_GITHUB_OAUTH_CLIENT_SECRET")
                .ok()
                .filter(|s| !s.is_empty()),
            session_ttl: Duration::from_secs(
                env::var("DSHC_HUB_SESSION_TTL_SECONDS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(86400),
            ),
            submission_rate_limit: rate_limit,
            max_source_body_bytes: env::var("DSHC_HUB_MAX_SOURCE_BYTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5 * 1024 * 1024),
            fetch_timeout: Duration::from_secs(
                env::var("DSHC_HUB_FETCH_TIMEOUT_SECONDS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(15),
            ),
            max_redirects: env::var("DSHC_HUB_MAX_REDIRECTS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10),
            max_manifest_bytes: env::var("DSHC_HUB_MAX_MANIFEST_BYTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(256 * 1024),
            sources: vec![],
        };
        Ok(cfg)
    }

    /// 读取并校验 `sources.toml`（§15：只注册明确允许的 source）。
    pub fn load_sources(&mut self) -> Result<(), ConfigError> {
        let path = &self.source_config;
        if !path.exists() {
            return Err(ConfigError::SourceFile(format!(
                "{} not found; create it or set DSHC_HUB_SOURCE_CONFIG",
                path.display()
            )));
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| ConfigError::SourceFile(format!("cannot read {}: {e}", path.display())))?;
        let file: SourceFile = toml::from_str(&raw).map_err(|e| {
            ConfigError::SourceFile(format!("parse error in {}: {e}", path.display()))
        })?;

        let mut seen = HashSet::new();
        for s in &file.source {
            if !seen.insert(s.id.clone()) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate source id in {}: {}",
                    path.display(),
                    s.id
                )));
            }
            // endpoint 必须是 https（§5.5 / §12.1）。
            CanonicalHttpsUrl::parse(&s.endpoint)
                .map_err(|e| ConfigError::Invalid(format!("source {} endpoint: {}", s.id, e)))?;
        }
        self.sources = file.source;
        Ok(())
    }

    /// 把配置中的 source 注册转为领域描述符。
    pub fn source_descriptors(&self) -> Result<Vec<SourceDescriptor>, ConfigError> {
        self.sources
            .iter()
            .map(|s| {
                let kind = match s.kind.to_lowercase().as_str() {
                    "official" => SourceKind::Official,
                    "community" | "" => SourceKind::Community,
                    other => {
                        return Err(ConfigError::Invalid(format!(
                            "source {}: unknown kind {other:?} (expected official|community)",
                            s.id
                        )))
                    }
                };
                let guidance_url = s
                    .guidance
                    .as_ref()
                    .map(|g| CanonicalHttpsUrl::parse(&g.url))
                    .transpose()
                    .map_err(|e| {
                        ConfigError::Invalid(format!("source {} guidance url: {}", s.id, e))
                    })?;
                let _ = guidance_url;
                Ok(SourceDescriptor::new(
                    SourceId::new(s.id.clone()),
                    s.display_name.clone(),
                    kind,
                    CanonicalHttpsUrl::parse(&s.endpoint).map_err(|e| {
                        ConfigError::Invalid(format!("source {} endpoint: {}", s.id, e))
                    })?,
                    s.priority,
                    s.enabled,
                    SourceCapabilities {
                        read: true,
                        submission_target: false,
                    },
                ))
            })
            .collect()
    }
}

#[derive(Debug, Deserialize)]
struct SourceFile {
    #[serde(default)]
    source: Vec<SourceConfig>,
}

pub fn rust_log_filter() -> String {
    env_or("DSHC_HUB_RUST_LOG", "info,dshc_hub=info")
}

/// 用于测试的配置辅助。
pub fn test_bind() -> String {
    "127.0.0.1:0".to_string()
}

impl SourceConfig {
    pub fn is_guidance(&self) -> bool {
        self.guidance.is_some()
    }
}

#[allow(dead_code)]
fn _assert_path(path: &Path) {
    let _ = path;
}
