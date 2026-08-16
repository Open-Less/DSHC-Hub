//! Router 组装（§8 / §10.1）：中间件（request-id、trace、CORS、body limit、
//! compression）+ 路由表 + 统一 404。

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Extension, State};
use axum::http::{header, Method, Request, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use crate::application::catalog_service::CatalogQueries;
use crate::application::submission_service::SubmissionCommands;
use crate::config::Config;
use crate::http::auth::{logout, oauth_callback, oauth_login, AuthManager};
use crate::http::error::ApiError;
use crate::http::health::{healthz, metrics, readyz, well_known_source};
use crate::http::plugins::{
    catalog_version, get_plugin, list_categories, list_plugins, list_sources,
};
use crate::http::rate_limit::RateLimiter;
use crate::http::submissions::{
    admin_accept, admin_hide, admin_list_submissions, admin_needs_changes, admin_publish,
    admin_reject, admin_sources, admin_sync_runs, admin_unhide, create_submission,
    forward_submission, get_submission, submission_targets, update_submission,
};
use crate::http::RequestId;
use crate::observability::Metrics;

pub const MAX_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub catalog: Arc<dyn CatalogQueries>,
    pub submissions: Arc<dyn SubmissionCommands>,
    pub auth: Arc<AuthManager>,
    pub metrics: Arc<Metrics>,
    pub rate_limiter: Arc<RateLimiter>,
}

impl AppState {
    pub fn new(
        cfg: Arc<Config>,
        catalog: Arc<dyn CatalogQueries>,
        submissions: Arc<dyn SubmissionCommands>,
        auth: Arc<AuthManager>,
        metrics: Arc<Metrics>,
    ) -> Self {
        let rate_limiter = Arc::new(RateLimiter::new(
            cfg.submission_rate_limit.window_seconds,
            cfg.submission_rate_limit.max_requests,
        ));
        AppState {
            cfg,
            catalog,
            submissions,
            auth,
            metrics,
            rate_limiter,
        }
    }

    pub async fn catalog_ready(&self) -> Result<bool, crate::error::CatalogError> {
        self.catalog.ready().await
    }
}

/// request-id 中间件：注入 Extension + 响应头（§8.1）。
pub async fn request_id_middleware(mut req: Request<axum::body::Body>, next: Next) -> Response {
    let id = uuid::Uuid::new_v4().simple().to_string();
    req.extensions_mut().insert(RequestId(id.clone()));
    let mut resp = next.run(req).await;
    if let Ok(v) = header::HeaderValue::from_str(&id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    resp
}

/// 指标中间件（§13 http_requests_total / http_request_duration_ms）。
pub async fn metrics_middleware(
    State(metrics): State<Arc<Metrics>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let start = Instant::now();
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    metrics.http_request(method.as_str(), status, start.elapsed().as_millis() as f64);
    resp
}

fn cors_layer(origins: &[String]) -> Option<CorsLayer> {
    if origins.is_empty() {
        return None;
    }
    // §12.4：明确的 CORS allowlist；不用带凭据的 `*`。
    let allow_origin = AllowOrigin::list(
        origins
            .iter()
            .filter_map(|o| o.parse::<header::HeaderValue>().ok()),
    );
    Some(
        CorsLayer::new()
            .allow_origin(allow_origin)
            .allow_methods(AllowMethods::list([Method::GET, Method::POST]))
            .allow_headers(AllowHeaders::list([
                header::CONTENT_TYPE,
                header::AUTHORIZATION,
                header::COOKIE,
                header::IF_NONE_MATCH,
                "x-idempotency-key".parse().unwrap(),
            ]))
            .expose_headers([
                header::ETAG,
                header::SET_COOKIE,
                "x-request-id".parse().unwrap(),
            ]),
    )
}

/// 统一 404（§8.1 错误格式）。
pub async fn not_found(Extension(rid): Extension<RequestId>) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found",
        "route not found",
        rid.as_str(),
    )
}

pub fn build_router(state: AppState) -> Router {
    let api = Router::new()
        .route("/plugins", get(list_plugins))
        .route("/plugins/:id", get(get_plugin))
        .route("/categories", get(list_categories))
        .route("/sources", get(list_sources))
        .route("/catalog/version", get(catalog_version))
        .route("/submissions", post(create_submission))
        .route("/submissions/:id", get(get_submission))
        .route("/submissions/:id", post(update_submission))
        .route("/submissions/:id/forward", post(forward_submission))
        .route("/submission-targets", get(submission_targets))
        .route("/auth/github/login", get(oauth_login))
        .route("/auth/github/callback", get(oauth_callback))
        .route("/auth/logout", post(logout))
        .route("/admin/submissions", get(admin_list_submissions))
        .route("/admin/submissions/:id/accept", post(admin_accept))
        .route("/admin/submissions/:id/reject", post(admin_reject))
        .route(
            "/admin/submissions/:id/needs-changes",
            post(admin_needs_changes),
        )
        .route("/admin/submissions/:id/publish", post(admin_publish))
        .route("/admin/plugins/:id/hide", post(admin_hide))
        .route("/admin/plugins/:id/unhide", post(admin_unhide))
        .route("/admin/sources", get(admin_sources))
        .route("/admin/sync-runs", get(admin_sync_runs));

    let router = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/.well-known/dshc-source.json", get(well_known_source))
        .nest("/api/v1", api)
        .fallback(not_found);

    let router = router
        .layer(from_fn(request_id_middleware))
        .layer(from_fn_with_state(
            state.metrics.clone(),
            metrics_middleware,
        ))
        .layer(TraceLayer::new_for_http())
        .layer(CompressionLayer::new())
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES));

    let router = match cors_layer(&state.cfg.cors_origins) {
        Some(cors) => router.layer(cors),
        None => router,
    };

    router.with_state(state)
}
