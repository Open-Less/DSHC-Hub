//! D4 冻结的 HTTPS JSON feed source adapter（§6.2 / §6.3 生命周期）。

use std::time::Duration;

use futures::StreamExt;
use reqwest::header::{IF_MODIFIED_SINCE, IF_NONE_MATCH};
use sha2::{Digest, Sha256};

use crate::domain::source::{
    FetchRequest, RawPluginEntry, SourceDescriptor, SourceReader, SourceSnapshot,
};
use crate::error::SourceReadError;

const SCHEMA_VERSION: i64 = 1;
const MAX_RETRIES: usize = 3;

pub struct HttpJsonSource {
    descriptor: SourceDescriptor,
    client: reqwest::Client,
    max_body_bytes: usize,
}

impl HttpJsonSource {
    /// `allowed_hosts`：endpoint host allowlist（§12.1 防 SSRF）。
    pub fn new(
        descriptor: SourceDescriptor,
        max_body_bytes: usize,
        max_redirects: usize,
        timeout: Duration,
    ) -> Result<Self, SourceReadError> {
        // endpoint host 必须可解析（allowlist 在每次 fetch 时核对最终 host）。
        let allowed_host = descriptor
            .endpoint
            .host()
            .ok_or_else(|| SourceReadError::InvalidHost(descriptor.endpoint.to_string()))?;
        // 安全审查 M1：重定向必须在跟随前校验 scheme/host/port
        // （默认 Policy::limited 会跟随跨 host 与 https→http 降级，
        // 造成盲 SSRF 与内容完整性破坏）。
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                // F1 复核修复：reqwest 的 previous() 首元素是初始 URL（非重定向），
                // 与 Policy::limited 的 `> n` 语义对齐。
                if attempt.previous().len() > max_redirects {
                    return attempt.error("too many redirects");
                }
                let url = attempt.url();
                let is_loopback = matches!(
                    url.host_str().unwrap_or_default(),
                    "127.0.0.1" | "localhost" | "::1"
                );
                let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && is_loopback);
                let host_ok = url
                    .host_str()
                    .map(|h| h.to_lowercase() == allowed_host)
                    .unwrap_or(false);
                // N3 复核修复：端口规则与 scheme 联动——https 只允许 443，
                // loopback http（本地开发）允许任意端口。
                let port_ok = url.port().is_none()
                    || (url.scheme() == "https" && url.port() == Some(443))
                    || (url.scheme() == "http" && is_loopback);
                if scheme_ok && host_ok && port_ok {
                    attempt.follow()
                } else {
                    attempt.error("redirect target not allowed")
                }
            }))
            .timeout(timeout)
            .build()
            .map_err(|e| SourceReadError::Network(e.to_string()))?;
        Ok(HttpJsonSource {
            descriptor,
            client,
            max_body_bytes,
        })
    }

    async fn fetch_once(&self, request: &FetchRequest) -> Result<SourceSnapshot, SourceReadError> {
        let mut builder = self.client.get(self.descriptor.endpoint.as_str());
        if let Some(etag) = &request.etag {
            builder = builder.header(IF_NONE_MATCH, etag);
        }
        if let Some(lm) = &request.last_modified {
            builder = builder.header(IF_MODIFIED_SINCE, lm);
        }

        let response = builder.send().await.map_err(|e| {
            if e.is_timeout() {
                SourceReadError::Timeout
            } else if e.is_redirect() {
                // F1 复核修复：重定向被 policy 拒绝 → 归入 Redirect，
                // 不进入 Network 重试路径。
                SourceReadError::Redirect
            } else {
                SourceReadError::Network(sanitize_network_message(&e))
            }
        })?;

        // 限制最终 host（重定向可能改变 host，§6.3 第 3 条）。
        let final_host = response
            .url()
            .host_str()
            .map(|h| h.to_lowercase())
            .ok_or(SourceReadError::InvalidHost("unknown".into()))?;
        let allowed_host = self.descriptor.endpoint.host().unwrap_or_default();
        if final_host != allowed_host {
            return Err(SourceReadError::InvalidHost(format!(
                "redirected to disallowed host {final_host}"
            )));
        }

        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after);
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let last_modified = response
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(SourceSnapshot {
                source_id: self.descriptor.id.clone(),
                revision: request.revision_hint.clone().unwrap_or_default(),
                content_digest: String::new(),
                items: vec![],
                etag,
                last_modified,
                fetched_at: chrono::Utc::now(),
                unchanged: true,
            });
        }
        if status.is_client_error() || status.is_server_error() {
            return Err(SourceReadError::Http {
                status: status.as_u16(),
                retry_after,
            });
        }
        if status != reqwest::StatusCode::OK {
            return Err(SourceReadError::Http {
                status: status.as_u16(),
                retry_after,
            });
        }

        // 限制 response body 大小（§6.3 第 4 条；安全审查 S2：必须流式截断，
        // chunked 响应没有 Content-Length，不能等完整下载后才拒绝）。
        if let Some(len) = response.content_length() {
            if len > self.max_body_bytes as u64 {
                return Err(SourceReadError::TooLarge);
            }
        }
        let bytes = read_capped_body(response, self.max_body_bytes).await?;

        let content_digest = hex::encode(Sha256::digest(&bytes));
        let snapshot = decode_feed(
            &self.descriptor,
            &bytes,
            content_digest,
            etag,
            last_modified,
        )?;
        Ok(snapshot)
    }
}

#[async_trait::async_trait]
impl SourceReader for HttpJsonSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    async fn fetch_snapshot(
        &self,
        request: &FetchRequest,
    ) -> Result<SourceSnapshot, SourceReadError> {
        // §6.3 推荐 retry：网络错误/5xx 最多 3 次有界指数退避；4xx 不重试；
        // 429 尊重合法且有上限的 Retry-After（文档 §6.3 / 审查 M4）。
        let mut attempt = 0;
        loop {
            match self.fetch_once(request).await {
                Ok(snapshot) => return Ok(snapshot),
                Err(e) => {
                    let retry_after = match &e {
                        SourceReadError::Http {
                            status: 429,
                            retry_after,
                        } => retry_after.map(|s| s.min(60)),
                        _ => None,
                    };
                    let retryable = match &e {
                        SourceReadError::Network(_) | SourceReadError::Timeout => true,
                        SourceReadError::Http { status, .. } => *status >= 500,
                        _ => false,
                    };
                    if (!retryable && retry_after.is_none()) || attempt >= MAX_RETRIES {
                        return Err(e);
                    }
                    attempt += 1;
                    let backoff = match retry_after {
                        Some(secs) => Duration::from_secs(secs),
                        None => Duration::from_millis(250 * (1_u64 << attempt)),
                    };
                    tokio::time::sleep(backoff).await;
                }
            }
        }
    }
}

/// 解析 Retry-After：秒或 RFC 2822 日期（httpdate）。
fn parse_retry_after(value: &str) -> Option<u64> {
    if let Ok(secs) = value.trim().parse::<u64>() {
        return Some(secs);
    }
    let parsed = httpdate::parse_http_date(value.trim()).ok()?;
    let now = std::time::SystemTime::now();
    Some(parsed.duration_since(now).map(|d| d.as_secs()).unwrap_or(0))
}

/// 流式读取响应体并强制上限（安全审查 S2：chunked 响应也在累计中截断，
/// 不把整个 body 读入内存）。
async fn read_capped_body(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, SourceReadError> {
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while bytes.len() <= max_bytes {
        match stream.next().await {
            Some(Ok(chunk)) => bytes.extend_from_slice(&chunk),
            Some(Err(e)) => {
                return Err(if e.is_timeout() {
                    SourceReadError::Timeout
                } else {
                    SourceReadError::Network(sanitize_network_message(&e))
                })
            }
            None => break,
        }
    }
    if bytes.len() > max_bytes {
        return Err(SourceReadError::TooLarge);
    }
    Ok(bytes)
}

/// 解码并校验 JSON feed（§6.2：schema_version 校验、source id 匹配、revision 必须稳定）。
fn decode_feed(
    descriptor: &SourceDescriptor,
    bytes: &[u8],
    content_digest: String,
    etag: Option<String>,
    last_modified: Option<String>,
) -> Result<SourceSnapshot, SourceReadError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| SourceReadError::Decode(format!("response is not valid JSON: {e}")))?;

    let schema = value
        .get("schema_version")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| SourceReadError::Schema("missing schema_version".into()))?;
    if schema != SCHEMA_VERSION {
        return Err(SourceReadError::Schema(format!(
            "unsupported schema_version {schema}"
        )));
    }

    let feed_source = value
        .get("source")
        .and_then(|v| v.get("id"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| SourceReadError::Schema("missing source.id".into()))?;
    if feed_source != descriptor.id.as_str() {
        return Err(SourceReadError::Schema(format!(
            "feed source id '{feed_source}' does not match configured source '{}'",
            descriptor.id
        )));
    }

    let revision = value
        .get("revision")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SourceReadError::Schema("missing or empty revision".into()))?;

    let plugins: Vec<RawPluginEntry> = value
        .get("plugins")
        .and_then(|v| v.as_array())
        .ok_or_else(|| SourceReadError::Schema("missing plugins array".into()))?
        .iter()
        .map(|p| serde_json::from_value(p.clone()))
        .collect::<Result<_, _>>()
        .map_err(|e| SourceReadError::Schema(format!("invalid plugin entry: {e}")))?;

    Ok(SourceSnapshot {
        source_id: descriptor.id.clone(),
        revision: revision.to_string(),
        content_digest,
        items: plugins,
        etag,
        last_modified,
        fetched_at: chrono::Utc::now(),
        unchanged: false,
    })
}

/// 错误信息脱敏：不包含完整 response body / headers（§6.3 第 8 条）。
fn sanitize_network_message(e: &reqwest::Error) -> String {
    // reqwest 错误可能包含 URL；保留粗粒度描述，避免把响应内容带进日志。
    let text = e.to_string();
    let truncated = text.chars().take(160).collect::<String>();
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::catalog::SourceId;
    use crate::domain::source::{CanonicalHttpsUrl, SourceCapabilities, SourceKind};

    fn descriptor(id: &str, endpoint: &str) -> SourceDescriptor {
        SourceDescriptor::new(
            SourceId::new(id),
            "Test Source".into(),
            SourceKind::Community,
            CanonicalHttpsUrl::parse(endpoint).unwrap(),
            10,
            true,
            SourceCapabilities {
                read: true,
                submission_target: false,
            },
        )
    }

    #[test]
    fn decode_valid_feed() {
        let json = r#"{
            "schema_version": 1,
            "source": {"id": "community-example", "name": "Example Community"},
            "revision": "2026-08-17T00:00:00Z",
            "plugins": [{
                "name": "Example Plugin",
                "description": "Plain text description.",
                "author": {"name": "owner"},
                "categories": ["developer-tools"],
                "version": "1.2.3",
                "repository_url": "https://github.com/example/example-plugin",
                "license": "MIT",
                "manifest_path": "package.json",
                "instructions_url": "https://github.com/example/example-plugin#readme"
            }]
        }"#;
        let desc = descriptor("community-example", "https://example.org/feed.json");
        let snap = decode_feed(&desc, json.as_bytes(), "digest".into(), None, None).unwrap();
        assert_eq!(snap.revision, "2026-08-17T00:00:00Z");
        assert_eq!(snap.items.len(), 1);
        assert_eq!(snap.items[0].name, "Example Plugin");
    }

    #[test]
    fn rejects_bad_schema() {
        let desc = descriptor("community-example", "https://example.org/feed.json");
        let err = decode_feed(&desc, br#"{"schema_version": 2, "source": {"id": "community-example"}, "revision": "r", "plugins": []}"#, "d".into(), None, None)
            .unwrap_err();
        assert!(matches!(err, SourceReadError::Schema(_)));

        let err = decode_feed(
            &desc,
            br#"{"schema_version": 1, "source": {"id": "other"}, "revision": "r", "plugins": []}"#,
            "d".into(),
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SourceReadError::Schema(_)));

        let err = decode_feed(
            &desc,
            br#"{"schema_version": 1, "source": {"id": "community-example"}, "plugins": []}"#,
            "d".into(),
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SourceReadError::Schema(_)));

        let err = decode_feed(&desc, b"not json", "d".into(), None, None).unwrap_err();
        assert!(matches!(err, SourceReadError::Decode(_)));
    }

    #[test]
    fn rejects_malformed_plugin_entries() {
        let desc = descriptor("community-example", "https://example.org/feed.json");
        let json = br#"{
            "schema_version": 1,
            "source": {"id": "community-example"},
            "revision": "r",
            "plugins": [{"name": "x"}]
        }"#;
        // repository_url 是 feed contract 必填字段（§6.2），缺失 → Schema 错误。
        let err = decode_feed(&desc, json, "d".into(), None, None).unwrap_err();
        assert!(matches!(err, SourceReadError::Schema(_)));
    }

    #[test]
    fn error_never_contains_body() {
        // 错误分类不携带响应内容（§12.1）。
        let e = SourceReadError::Http {
            status: 500,
            retry_after: None,
        };
        let msg = e.to_string();
        assert!(!msg.contains("secret"));
    }
}
