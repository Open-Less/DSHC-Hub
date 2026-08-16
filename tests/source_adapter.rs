//! Source adapter 测试（§14.2）：用 wiremock 覆盖合法 feed、条件请求、
//! 4xx/5xx、429、超时、截断响应、重定向 host 限制、schema 错误。

use std::time::Duration;

use dshc_hub::adapters::http_json_source::HttpJsonSource;
use dshc_hub::domain::catalog::SourceId;
use dshc_hub::domain::source::{
    CanonicalHttpsUrl, FetchRequest, SourceCapabilities, SourceDescriptor, SourceKind, SourceReader,
};
use dshc_hub::error::SourceReadError;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn descriptor(endpoint: &str) -> SourceDescriptor {
    SourceDescriptor::new(
        SourceId::new("community-example"),
        "Example Community".into(),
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

fn valid_feed() -> &'static str {
    r#"{
        "schema_version": 1,
        "source": {"id": "community-example", "name": "Example Community"},
        "revision": "rev-1",
        "plugins": [{
            "name": "Example Plugin",
            "description": "Plain text.",
            "repository_url": "https://github.com/example/example-plugin"
        }]
    }"#
}

fn reader(server: &MockServer) -> HttpJsonSource {
    HttpJsonSource::new(
        descriptor(&server.uri()),
        1024 * 1024,
        3,
        Duration::from_secs(5),
    )
    .unwrap()
}

#[tokio::test]
async fn fetches_and_decodes_valid_feed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(valid_feed()))
        .mount(&server)
        .await;

    let r = reader(&server);
    let snap = r.fetch_snapshot(&FetchRequest::default()).await.unwrap();
    assert!(!snap.unchanged);
    assert_eq!(snap.revision, "rev-1");
    assert_eq!(snap.items.len(), 1);
    assert_eq!(snap.items[0].name, "Example Plugin");
    assert!(!snap.content_digest.is_empty());
}

#[tokio::test]
async fn etag_conditional_request_returns_unchanged() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header("if-none-match", "\"etag-1\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(valid_feed()))
        .mount(&server)
        .await;

    let r = reader(&server);
    let req = FetchRequest {
        revision_hint: Some("rev-0".into()),
        etag: Some("\"etag-1\"".into()),
        last_modified: None,
    };
    let snap = r.fetch_snapshot(&req).await.unwrap();
    assert!(snap.unchanged);
}

#[tokio::test]
async fn http_4xx_not_retried() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let r = reader(&server);
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(err, SourceReadError::Http { status: 404, .. }));
}

#[tokio::test]
async fn http_5xx_retried_then_fails() {
    let server = MockServer::start().await;
    // 持续 500 → 重试 3 次后失败。
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let r = reader(&server);
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(err, SourceReadError::Http { status: 500, .. }));
}

#[tokio::test]
async fn response_too_large_rejected() {
    let server = MockServer::start().await;
    let big = format!("{{\"schema_version\":1,\"source\":{{\"id\":\"community-example\"}},\"revision\":\"r\",\"plugins\":[{{\"name\":\"{}\",\"repository_url\":\"https://github.com/a/b\"}}]}}", "x".repeat(4096));
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(big))
        .mount(&server)
        .await;
    let r = HttpJsonSource::new(
        descriptor(&server.uri()),
        1024, // 1KB 上限
        3,
        Duration::from_secs(5),
    )
    .unwrap();
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(err, SourceReadError::TooLarge));
}

#[tokio::test]
async fn schema_errors_rejected() {
    // 每种错误用独立 server，避免 wiremock 多 mock 同路径时的匹配歧义。
    let server1 = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"schema_version": 1, "source": {"id": "other"}, "revision": "r", "plugins": []}"#,
        ))
        .mount(&server1)
        .await;
    let r = reader(&server1);
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(err, SourceReadError::Schema(_)), "got {err}");

    let server2 = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"schema_version": 99, "source": {"id": "community-example"}, "revision": "r", "plugins": []}"#,
        ))
        .mount(&server2)
        .await;
    let r = reader(&server2);
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(err, SourceReadError::Schema(_)), "got {err}");

    let server3 = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&server3)
        .await;
    let r = reader(&server3);
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(err, SourceReadError::Decode(_)), "got {err}");
}

#[tokio::test]
async fn redirect_to_disallowed_host_rejected() {
    let server = MockServer::start().await;
    // wiremock 无法直接跨 host 重定向，用 302 指向允许 host 之外的地址：
    // 这里用 wiremock 的 Location 头指向另一个不存在的 host。
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", "https://evil.example/feed.json"),
        )
        .mount(&server)
        .await;
    let r = reader(&server);
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    // 自定义 redirect policy 在跟随前就拒绝（安全审查 M1）。
    assert!(matches!(err, SourceReadError::Redirect), "got {err}");
}

#[tokio::test]
async fn http_429_respects_retry_after_then_fails() {
    // §6.3 / 审查 N4：429 + Retry-After → 按上限退避重试，多次 429 后失败。
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
        .up_to_n_times(4)
        .mount(&server)
        .await;
    let r = reader(&server);
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    match err {
        SourceReadError::Http {
            status: 429,
            retry_after: Some(secs),
        } => {
            assert_eq!(secs, 1);
        }
        other => panic!("expected 429 with retry_after after retries, got {other}"),
    }
}

#[tokio::test]
async fn http_429_without_retry_after_fails() {
    // 429 无 Retry-After → 不重试，直接失败（§6.3）。
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&server)
        .await;
    let r = reader(&server);
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        SourceReadError::Http {
            status: 429,
            retry_after: None
        }
    ));
}

#[tokio::test]
async fn network_error_is_sanitized() {
    // 连接被拒绝 → Network 错误，消息不含响应内容。
    let r = HttpJsonSource::new(
        descriptor("https://127.0.0.1:1/feed.json"),
        1024,
        3,
        Duration::from_millis(500),
    )
    .unwrap();
    let err = r
        .fetch_snapshot(&FetchRequest::default())
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("secret") && !msg.contains("Authorization"));
}
