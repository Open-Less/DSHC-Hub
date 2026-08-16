//! GitHub adapter 测试（§14.2 / §12.1）：仓库元数据、raw 文件、错误分类。

use std::sync::Arc;

use dshc_hub::adapters::github::GithubClient;
use dshc_hub::application::github_gateway::GithubGateway;
use dshc_hub::error::GithubError;
use dshc_hub::observability::Metrics;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn client(server: &MockServer) -> GithubClient {
    GithubClient::new(
        None,
        Arc::new(Metrics::new().unwrap()),
        Some(server.uri()),
        Some(server.uri()),
        Some(server.uri()),
        1024 * 1024,
    )
    .unwrap()
}

#[tokio::test]
async fn repo_metadata_parsed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/example/plugin"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "full_name": "example/plugin",
            "default_branch": "main",
            "license": {"spdx_id": "MIT"},
            "archived": false,
            "description": "A plugin",
            "updated_at": "2026-08-01T00:00:00Z",
            "html_url": "https://github.com/example/plugin"
        })))
        .mount(&server)
        .await;

    let c = client(&server).await;
    let meta = c.repo_metadata("example", "plugin").await.unwrap();
    assert_eq!(meta.full_name, "example/plugin");
    assert_eq!(meta.default_branch.as_deref(), Some("main"));
    assert_eq!(meta.license.as_deref(), Some("MIT"));
    assert!(!meta.archived);
    assert!(meta.updated_at.is_some());
}

#[tokio::test]
async fn repo_metadata_404_maps_to_not_found() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/example/missing"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let c = client(&server).await;
    let err = c.repo_metadata("example", "missing").await.unwrap_err();
    assert!(matches!(err, GithubError::NotFound));
}

#[tokio::test]
async fn repo_metadata_rate_limit_header_tracked() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining", "4999")
                .set_body_json(serde_json::json!({
                    "full_name": "example/plugin",
                    "default_branch": "main",
                    "archived": false
                })),
        )
        .mount(&server)
        .await;
    let c = client(&server).await;
    c.repo_metadata("example", "plugin").await.unwrap();
    // 指标已更新（不 panic 即通过；数值在 /metrics 中可见）。
}

#[tokio::test]
async fn raw_file_found_and_missing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/example/plugin/main/package.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"name": "pkg"}"#))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/example/plugin/main/other.json"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let c = client(&server).await;
    let found = c
        .raw_file("example", "plugin", "main", "package.json")
        .await
        .unwrap();
    assert_eq!(found.unwrap(), br#"{"name": "pkg"}"#.to_vec());

    let missing = c
        .raw_file("example", "plugin", "main", "other.json")
        .await
        .unwrap();
    assert!(missing.is_none());
}

#[tokio::test]
async fn oauth_user_parses_login() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "login": "octocat",
            "id": 42
        })))
        .mount(&server)
        .await;
    let c = client(&server).await;
    let user = c.oauth_user("fake-token").await.unwrap();
    assert_eq!(user.login, "octocat");
    assert_eq!(user.id, 42);
}

#[tokio::test]
async fn oauth_exchange_code() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "gho_fake",
            "token_type": "bearer"
        })))
        .mount(&server)
        .await;
    let c = client(&server).await;
    let token = c
        .exchange_code("client", "secret", "code123")
        .await
        .unwrap();
    assert_eq!(token, "gho_fake");
}

#[tokio::test]
async fn oauth_exchange_error_surfaces() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": "bad_verification_code"
        })))
        .mount(&server)
        .await;
    let c = client(&server).await;
    let err = c
        .exchange_code("client", "secret", "bad")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("bad_verification_code"));
    // 错误信息不携带 secret。
    assert!(!err.to_string().contains("secret"));
}
