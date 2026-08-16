//! HTTP 集成测试（§14.4）：完整 router + in-memory repository。
//! 覆盖：分页/过滤/搜索/排序/ETag、CORS、rate limit、统一错误、
//! 投稿状态机、隐藏条目不出现在公开查询。

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use chrono::Utc;
use dshc_hub::adapters::github::GithubClient;
use dshc_hub::application::github_gateway::GithubGateway;
use dshc_hub::application::repository::CatalogRepository;
use dshc_hub::application::submission_service::{GuidanceSpec, SubmissionService};
use dshc_hub::config::{Config, RateLimitConfig};
use dshc_hub::domain::catalog::{CatalogItem, CatalogItemStatus, SourceId};
use dshc_hub::domain::source::RawPluginEntry;
use dshc_hub::domain::submission::GithubMeta;
use dshc_hub::error::GithubError;
use dshc_hub::http::auth::AuthManager;
use dshc_hub::http::router::{build_router, AppState};
use dshc_hub::observability::Metrics;
use serde_json::{json, Value};
use tower::ServiceExt;

fn test_config() -> Config {
    Config {
        http_bind: "127.0.0.1:0".into(),
        database_url: None,
        public_base_url: "http://hub.test".into(),
        cors_origins: vec!["http://allowed.test".into()],
        source_config: "unused.toml".into(),
        github_token: None,
        admin_token: Some("admin-secret".into()),
        github_oauth_client_id: None,
        github_oauth_client_secret: None,
        session_ttl: Duration::from_secs(3600),
        submission_rate_limit: RateLimitConfig {
            window_seconds: 60,
            max_requests: 5,
        },
        max_source_body_bytes: 1024 * 1024,
        fetch_timeout: Duration::from_secs(5),
        max_redirects: 5,
        max_manifest_bytes: 1024 * 1024,
        sources: vec![],
    }
}

/// 固定行为的 GitHub fake（§14：不依赖外网）。
struct FakeGithub {
    archived: bool,
}

#[async_trait::async_trait]
impl GithubGateway for FakeGithub {
    async fn repo_metadata(&self, owner: &str, repo: &str) -> Result<GithubMeta, GithubError> {
        if owner == "missing" {
            return Err(GithubError::NotFound);
        }
        Ok(GithubMeta {
            full_name: format!("{owner}/{repo}"),
            default_branch: Some("main".into()),
            license: Some("MIT".into()),
            archived: self.archived,
            description: Some("Official description".into()),
            updated_at: Some(Utc::now()),
            html_url: format!("https://github.com/{owner}/{repo}"),
        })
    }

    async fn raw_file(
        &self,
        _owner: &str,
        _repo: &str,
        _branch: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, GithubError> {
        if path == "package.json" {
            Ok(Some(
                br#"{"name": "example-plugin", "version": "1.0.0"}"#.to_vec(),
            ))
        } else {
            Ok(None)
        }
    }
}

struct TestApp {
    router: Router,
    repo: Arc<dyn CatalogRepository>,
}

async fn build_test_app() -> TestApp {
    build_test_app_with_config(test_config()).await
}

async fn build_test_app_with_config(cfg: Config) -> TestApp {
    let repo: Arc<dyn CatalogRepository> =
        Arc::new(dshc_hub::adapters::in_memory_catalog::InMemoryCatalog::new());
    let cfg = Arc::new(cfg);
    let metrics = Arc::new(Metrics::new().unwrap());
    let github: Arc<dyn GithubGateway> = Arc::new(FakeGithub { archived: false });
    let github_client =
        Arc::new(GithubClient::new(None, metrics.clone(), None, None, None, 1024 * 1024).unwrap());
    let guidance = vec![GuidanceSpec {
        source_id: SourceId::new("community-example"),
        display_name: "Example Community".into(),
        url: "https://example.org/contribute".into(),
        template_kind: "markdown".into(),
        template: Some("Name: {{name}}\nRepo: {{repository_url}}".into()),
    }];
    let submissions = Arc::new(SubmissionService::new(
        repo.clone(),
        github,
        Arc::new(dshc_hub::application::time::UtcClock),
        metrics.clone(),
        guidance,
    ));
    let catalog = Arc::new(dshc_hub::application::catalog_service::CatalogService::new(
        repo.clone(),
    ));
    let state = AppState::new(
        cfg,
        catalog,
        submissions,
        Arc::new(AuthManager::new(github_client)),
        metrics,
    );
    let router = build_router(state);
    TestApp { router, repo }
}

/// 构造一个插件条目（走 normalize 通道）。注意 publish 是整库替换
/// （§11 投影重建），测试需批量发布。
async fn make_item(name: &str, url: &str, categories: Vec<&str>, desc: &str) -> CatalogItem {
    let raw = RawPluginEntry {
        name: name.into(),
        description: desc.into(),
        author: None,
        categories: categories.into_iter().map(|s| s.to_string()).collect(),
        version: Some("1.0.0".into()),
        repository_url: url.into(),
        license: Some("MIT".into()),
        manifest_path: None,
        instructions_url: None,
    };
    let out = dshc_hub::application::aggregation_service::normalize_entry(&raw);
    let entry = out.item.unwrap();
    let mut item = CatalogItem::from_identity(entry.identity.clone());
    item.name = entry.name;
    item.description = entry.description;
    item.author = dshc_hub::domain::catalog::Author { name: entry.author };
    item.categories = entry.categories;
    item.version = entry.version;
    item.raw_version = entry.raw_version;
    item.license = entry.license;
    item.install = entry.install;
    item.source_ids = vec![SourceId::new("official")];
    item.status = CatalogItemStatus::Pending;
    item
}

async fn publish(app: &TestApp, items: Vec<CatalogItem>) {
    app.repo.publish(&items).await.unwrap();
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(t) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = builder
        .body(
            body.map(|b| Body::from(b.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

// ---- health / metrics ----

#[tokio::test]
async fn health_endpoints() {
    let app = build_test_app().await;
    let (status, body) = send(&app.router, Method::GET, "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");

    let (status, _) = send(&app.router, Method::GET, "/readyz", None, None).await;
    assert_eq!(status, StatusCode::OK);

    // /metrics 是 text/plain，不走 JSON 解析。
    let req = Request::builder()
        .uri("/metrics")
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("http_requests_total"),
        "metrics missing counters: {text}"
    );
}

#[tokio::test]
async fn catalog_unavailable_before_publish() {
    let app = build_test_app().await;
    let (status, body) = send(&app.router, Method::GET, "/api/v1/plugins", None, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "catalog_unavailable");
}

#[tokio::test]
async fn unknown_route_returns_unified_404() {
    let app = build_test_app().await;
    let (status, body) = send(&app.router, Method::GET, "/api/v1/nope", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
    assert!(body["error"]["request_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
}

#[tokio::test]
async fn error_responses_have_request_id() {
    let app = build_test_app().await;
    let (status, body) = send(
        &app.router,
        Method::GET,
        "/api/v1/plugins/plg_missing",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"]["request_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
}

// ---- plugins ----

#[tokio::test]
async fn list_plugins_basic_and_filtering() {
    let app = build_test_app().await;
    publish(
        &app,
        vec![
            make_item(
                "Alpha Plugin",
                "https://github.com/alice/alpha",
                vec!["agent"],
                "alpha desc",
            )
            .await,
            make_item(
                "Beta Tool",
                "https://github.com/bob/beta",
                vec!["developer-tools"],
                "beta desc",
            )
            .await,
            make_item(
                "Gamma UI",
                "https://github.com/carol/gamma",
                vec!["ui"],
                "gamma desc",
            )
            .await,
        ],
    )
    .await;

    let (status, body) = send(&app.router, Method::GET, "/api/v1/plugins", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"].as_array().unwrap().len(), 3);
    assert_eq!(body["page"]["limit"], 24);
    assert!(body["meta"]["catalog_version"]
        .as_str()
        .unwrap()
        .starts_with("cat_"));

    // q 搜索（name / description / author 不区分大小写）。
    let (_, body) = send(
        &app.router,
        Method::GET,
        "/api/v1/plugins?q=beta",
        None,
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"][0]["name"], "Beta Tool");

    // category 过滤（可重复）。
    let (_, body) = send(
        &app.router,
        Method::GET,
        "/api/v1/plugins?category=agent&category=ui",
        None,
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 2);

    // source 过滤。
    let (_, body) = send(
        &app.router,
        Method::GET,
        "/api/v1/plugins?source=official",
        None,
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 3);
    let (_, body) = send(
        &app.router,
        Method::GET,
        "/api/v1/plugins?source=unknown",
        None,
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 0);

    // 未知 query 参数默认忽略（§8.1）。
    let (status, _) = send(
        &app.router,
        Method::GET,
        "/api/v1/plugins?bogus=1",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // limit clamp：0 → 1，1000 → 100。
    let (_, body) = send(
        &app.router,
        Method::GET,
        "/api/v1/plugins?limit=1000",
        None,
        None,
    )
    .await;
    assert_eq!(body["page"]["limit"], 100);
}

#[tokio::test]
async fn pagination_is_stable_and_complete() {
    let app = build_test_app().await;
    let mut items = vec![];
    for i in 0..7 {
        items.push(
            make_item(
                &format!("Plugin {i:02}"),
                &format!("https://github.com/user/p{i:02}"),
                vec!["agent"],
                "d",
            )
            .await,
        );
    }
    publish(&app, items).await;
    let mut seen = vec![];
    let mut cursor: Option<String> = None;
    loop {
        let uri = match &cursor {
            Some(c) => format!("/api/v1/plugins?limit=3&cursor={c}"),
            None => "/api/v1/plugins?limit=3".to_string(),
        };
        let (_, body) = send(&app.router, Method::GET, &uri, None, None).await;
        let items = body["data"].as_array().unwrap();
        for item in items {
            seen.push(item["id"].as_str().unwrap().to_string());
        }
        cursor = body["page"]["next_cursor"].as_str().map(|s| s.to_string());
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 7);
    // 无重复、无遗漏。
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 7);

    // 非法 cursor → 400。
    let (status, _) = send(
        &app.router,
        Method::GET,
        "/api/v1/plugins?cursor=!!!",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn etag_returns_304() {
    let app = build_test_app().await;
    publish(
        &app,
        vec![make_item("A", "https://github.com/u/a", vec![], "d").await],
    )
    .await;
    let req = Request::builder()
        .uri("/api/v1/plugins")
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let etag = resp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(!etag.is_empty());

    let req = Request::builder()
        .uri("/api/v1/plugins")
        .header(header::IF_NONE_MATCH, etag)
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn detail_and_hidden_items() {
    let app = build_test_app().await;
    publish(
        &app,
        vec![
            make_item(
                "Visible",
                "https://github.com/u/visible",
                vec!["agent"],
                "vis",
            )
            .await,
        ],
    )
    .await;
    let (_, body) = send(&app.router, Method::GET, "/api/v1/plugins", None, None).await;
    let id = body["data"][0]["id"].as_str().unwrap().to_string();

    let (status, detail) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/plugins/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["name"], "Visible");
    assert_eq!(detail["license"], "MIT");
    assert!(detail["provenance"].is_array());
    assert_eq!(detail["status"], "published");
    // 详情不含内部字段。
    assert!(detail.get("source_ids_jsonb").is_none());
    assert!(detail.get("token").is_none());

    // 下架（admin）→ 公开查询不可见。
    let (status, _) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/plugins/{id}/hide"),
        Some(json!({})),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = send(&app.router, Method::GET, "/api/v1/plugins", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"].as_array().unwrap().len(), 0);
    // 详情 404。
    let (status, _) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/plugins/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 恢复。
    let (_, _) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/plugins/{id}/unhide"),
        Some(json!({})),
        Some("admin-secret"),
    )
    .await;
    let (_, body) = send(&app.router, Method::GET, "/api/v1/plugins", None, None).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn detail_returns_default_branch() {
    // 审查 L2：详情返回 GitHub 默认分支（投稿发布路径）。
    let app = build_test_app().await;
    let (_, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({ "repository_url": "https://github.com/bob/branchy" })),
        Some("admin-secret"),
    )
    .await;
    let sub_id = body["submission"]["id"].as_str().unwrap().to_string();
    let (_, _) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/submissions/{sub_id}/accept"),
        Some(json!({})),
        Some("admin-secret"),
    )
    .await;
    let (_, body) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/submissions/{sub_id}/publish"),
        Some(json!({})),
        Some("admin-secret"),
    )
    .await;
    let item_id = body["catalog_item_id"].as_str().unwrap().to_string();
    let (status, detail) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/plugins/{item_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["default_branch"], "main");
}

#[tokio::test]
async fn categories_and_sources_endpoints() {
    let app = build_test_app().await;
    let (status, body) = send(&app.router, Method::GET, "/api/v1/categories", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let cats = body.as_array().unwrap();
    assert!(cats.iter().any(|c| c["id"] == "agent"));
    assert!(cats.iter().any(|c| c["id"] == "other"));

    let (status, body) = send(&app.router, Method::GET, "/api/v1/sources", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.as_array().unwrap().is_empty());
    // 公开响应不含 endpoint。
    assert!(body.to_string().find("endpoint").is_none());
}

#[tokio::test]
async fn cors_allowlist() {
    let app = build_test_app().await;
    // 允许的来源 → preflight 通过并返回 allow-origin。
    let req = Request::builder()
        .method(Method::OPTIONS)
        .uri("/api/v1/plugins")
        .header(header::ORIGIN, "http://allowed.test")
        .header("access-control-request-method", "GET")
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("access-control-allow-origin").unwrap(),
        "http://allowed.test"
    );

    // 未允许的来源 → 无 allow-origin 头。
    let req = Request::builder()
        .method(Method::OPTIONS)
        .uri("/api/v1/plugins")
        .header(header::ORIGIN, "http://evil.test")
        .header("access-control-request-method", "GET")
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert!(resp.headers().get("access-control-allow-origin").is_none());
}

// ---- submissions ----

#[tokio::test]
async fn submission_flow_end_to_end() {
    let app = build_test_app().await;
    let payload = json!({
        "repository_url": "https://github.com/alice/new-plugin",
        "name": "New Plugin",
        "description": "user supplied",
        "categories": ["agent"],
        "target_source_id": "official",
    });

    // 未认证 → 401。
    let (status, _) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(payload.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 认证提交（admin token 充当身份）。
    let (status, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(payload.clone()),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "awaiting_review");
    let sub_id = body["submission"]["id"].as_str().unwrap().to_string();

    // 重复提交 → 409。
    let (status, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(payload),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "duplicate_submission");
    assert!(body["error"]["details"]["existing_submission_id"]
        .as_str()
        .is_some());

    // 状态查询。
    let (status, body) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/submissions/{sub_id}"),
        None,
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "awaiting_review");

    // 无效 URL → 422。
    let (status, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({ "repository_url": "https://evil.example/x" })),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_repository_url");

    // 已发布目录里有该仓库 → 422 duplicate_repository。
    // （通过 admin publish 之后验证。）

    // 审核：reject 需要 reason。
    let (status, _) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/submissions/{sub_id}/reject"),
        Some(json!({})),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/submissions/{sub_id}/reject"),
        Some(json!({ "reason": "duplicate of existing" })),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (_, body) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/submissions/{sub_id}"),
        None,
        Some("admin-secret"),
    )
    .await;
    assert_eq!(body["status"], "rejected");

    // 新提交 → accept → publish → 出现在 /plugins。
    let (_, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({ "repository_url": "https://github.com/bob/ready" })),
        Some("admin-secret"),
    )
    .await;
    let sub_id = body["submission"]["id"].as_str().unwrap().to_string();
    let (status, _) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/submissions/{sub_id}/accept"),
        Some(json!({})),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/submissions/{sub_id}/publish"),
        Some(json!({})),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let item_id = body["catalog_item_id"].as_str().unwrap().to_string();

    let (status, body) = send(&app.router, Method::GET, "/api/v1/plugins", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    // 名称优先取 manifest parser 验证过的 package_name（§8.3：用户输入只是建议）。
    assert_eq!(body["data"][0]["name"], "example-plugin");
    // 结构化安装规格（D5）：由 manifest parser 生成，不返回可执行命令。
    assert_eq!(body["data"][0]["install"]["install_mode"], "auto");
    assert_eq!(body["data"][0]["install"]["package_name"], "example-plugin");
    assert!(body.to_string().find("dsh plugin").is_none());

    // 已发布仓库再次提交 → duplicate_repository。
    let (status, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({ "repository_url": "https://github.com/bob/ready" })),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "duplicate_repository");

    // 详情含 provenance 与 catalog_version。
    let (status, detail) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/plugins/{item_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["provenance"][0]["source_id"], "official");
}

#[tokio::test]
async fn needs_changes_and_resubmit() {
    let app = build_test_app().await;
    let (_, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({ "repository_url": "https://github.com/user/needs-work" })),
        Some("admin-secret"),
    )
    .await;
    let sub_id = body["submission"]["id"].as_str().unwrap().to_string();

    let (status, body) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/admin/submissions/{sub_id}/needs-changes"),
        Some(json!({ "reason": "add license" })),
        Some("admin-secret"),
    )
    .await;
    eprintln!("needs-changes response: {status} {body}");
    assert_eq!(status, StatusCode::NO_CONTENT);

    // 用户重新提交（needs_changes → received → awaiting_review）。
    let (status, body) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/submissions/{sub_id}"),
        Some(json!({ "repository_url": "https://github.com/user/needs-work", "name": "Fixed" })),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "awaiting_review");
    assert_eq!(body["submission"]["name"], "Fixed");
}

#[tokio::test]
async fn submission_guarded_by_identity() {
    let app = build_test_app().await;
    // 其他用户（fake session token）不能查看别人的提交 → 401（无会话）。
    // 这里直接验证：无 token 的 GET → 401。
    let (_, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({ "repository_url": "https://github.com/user/private-sub" })),
        Some("admin-secret"),
    )
    .await;
    let sub_id = body["submission"]["id"].as_str().unwrap().to_string();
    let (status, _) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/submissions/{sub_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn forward_generates_template_not_submission() {
    let app = build_test_app().await;
    let (_, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({
            "repository_url": "https://github.com/user/forward-me",
            "target_source_id": "community-example",
            "name": "Forward Me"
        })),
        Some("admin-secret"),
    )
    .await;
    let sub_id = body["submission"]["id"].as_str().unwrap().to_string();

    let (status, body) = send(
        &app.router,
        Method::POST,
        &format!("/api/v1/submissions/{sub_id}/forward"),
        None,
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["target_source_id"], "community-example");
    assert!(body["content"]
        .as_str()
        .unwrap()
        .contains("Name: Forward Me"));

    // 状态未被标记为已提交（§9.2）。
    let (_, status_body) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/submissions/{sub_id}"),
        None,
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status_body["status"], "awaiting_review");

    // submission-targets 列表。
    let (status, body) = send(
        &app.router,
        Method::GET,
        "/api/v1/submission-targets",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.as_array().unwrap()[0]["source_id"],
        "community-example"
    );
}

#[tokio::test]
async fn rate_limit_blocks_abuse() {
    let app = build_test_app().await;
    let mut got_429 = false;
    for _ in 0..8 {
        let (status, _) = send(
            &app.router,
            Method::POST,
            "/api/v1/submissions",
            Some(json!({ "repository_url": "https://github.com/user/ratelimit" })),
            Some("admin-secret"),
        )
        .await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            got_429 = true;
            break;
        }
    }
    assert!(got_429, "expected 429 after exceeding rate limit");
}

#[tokio::test]
async fn admin_requires_admin_role() {
    let app = build_test_app().await;
    // 无 token → 401。
    let (status, _) = send(
        &app.router,
        Method::GET,
        "/api/v1/admin/submissions",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // 错误 token → 401。
    let (status, _) = send(
        &app.router,
        Method::GET,
        "/api/v1/admin/submissions",
        None,
        Some("wrong-token"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_json_fields_are_ignored() {
    let app = build_test_app().await;
    let (status, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({
            "repository_url": "https://github.com/user/extra-fields",
            "evil_field": "<script>alert(1)</script>",
            "token": "should-not-be-stored"
        })),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sub_id = body["submission"]["id"].as_str().unwrap().to_string();
    let (_, status_body) = send(
        &app.router,
        Method::GET,
        &format!("/api/v1/submissions/{sub_id}"),
        None,
        Some("admin-secret"),
    )
    .await;
    // 未知字段不进入存储（§8.1）。
    assert!(status_body.to_string().find("evil_field").is_none());
    assert!(status_body
        .to_string()
        .find("should-not-be-stored")
        .is_none());
}

#[tokio::test]
async fn malformed_json_returns_unified_400() {
    let app = build_test_app().await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/submissions")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer admin-secret")
        .body(Body::from("{\"repository_url\": "))
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["error"]["code"], "invalid_json");
    assert!(value["error"]["request_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
}

#[tokio::test]
async fn oversized_body_rejected() {
    let app = build_test_app().await;
    let huge = json!({ "repository_url": "https://github.com/u/x", "description": "x".repeat(2 * 1024 * 1024) });
    let body_str = huge.to_string();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/submissions")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer admin-secret")
        .header(header::CONTENT_LENGTH, body_str.len().to_string())
        .body(Body::from(body_str))
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn submission_rejects_html_and_oversized_fields() {
    // 审查 M3：用户 name/description 与聚合通道同等校验。
    let app = build_test_app().await;
    let (status, body) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({
            "repository_url": "https://github.com/user/xss",
            "name": "<script>alert(1)</script>"
        })),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_name");

    let (status, _) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({
            "repository_url": "https://github.com/user/long",
            "description": "x".repeat(5000)
        })),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // 合法提交正常。
    let (status, _) = send(
        &app.router,
        Method::POST,
        "/api/v1/submissions",
        Some(json!({ "repository_url": "https://github.com/user/clean" })),
        Some("admin-secret"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn oauth_login_sets_nonce_cookie_and_callback_requires_it() {
    // 审查 M4：login 下发预认证 nonce；callback 缺 nonce cookie → 400。
    let mut cfg = test_config();
    cfg.github_oauth_client_id = Some("client-id".into());
    cfg.github_oauth_client_secret = Some("client-secret".into());
    let app = build_test_app_with_config(cfg).await;

    let req = Request::builder()
        .uri("/api/v1/auth/github/login")
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        set_cookie.contains("dshc_hub_oauth_nonce="),
        "nonce cookie missing: {set_cookie}"
    );

    // 无 nonce cookie 的 callback → 400（在 exchange 之前就被拒）。
    let req = Request::builder()
        .uri("/api/v1/auth/github/callback?code=x&state=y")
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn oauth_login_requires_config() {
    let app = build_test_app().await;
    let (status, body) = send(
        &app.router,
        Method::GET,
        "/api/v1/auth/github/login",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "oauth_not_configured");
}

#[tokio::test]
async fn debug_raw_body() {
    let app = build_test_app().await;
    publish(
        &app,
        vec![
            make_item("A", "https://github.com/u/a", vec!["agent"], "d").await,
            make_item("B", "https://github.com/u/b", vec!["ui"], "d").await,
        ],
    )
    .await;
    let req = Request::builder()
        .uri("/api/v1/plugins?category=agent&category=ui")
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    eprintln!(
        "status={} len={} raw={:?}",
        status,
        bytes.len(),
        String::from_utf8_lossy(&bytes[..bytes.len().min(200)])
    );
}
