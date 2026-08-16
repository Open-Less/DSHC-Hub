//! 健康检查（§8.2 / §15）：/healthz 不检查外部 source；/readyz 检查
//! 数据库和最近目录状态。/metrics 输出 Prometheus 文本。

use axum::extract::{Extension, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::http::dto::{HealthDto, ReadyDto};
use crate::http::router::AppState;
use crate::http::RequestId;

pub async fn healthz() -> Json<HealthDto> {
    Json(HealthDto { status: "ok" })
}

pub async fn readyz(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
) -> Result<Response, crate::http::error::ApiError> {
    let rid = rid.as_str();
    let database = state
        .catalog_ready()
        .await
        .map_err(|e| crate::http::error::ApiError::from_catalog(e, rid))?;
    let version = state
        .catalog
        .catalog_version()
        .await
        .map_err(|e| crate::http::error::ApiError::from_catalog(e, rid))?;
    let published_at = state
        .catalog
        .catalog_published_at()
        .await
        .map_err(|e| crate::http::error::ApiError::from_catalog(e, rid))?;

    let body = ReadyDto {
        status: if database { "ok" } else { "unavailable" },
        database,
        catalog_version: version.map(|v| v.as_str().to_string()),
        last_publish_at: published_at,
    };
    if database {
        Ok(Json(body).into_response())
    } else {
        let mut resp = Json(body).into_response();
        *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        Ok(resp)
    }
}

/// GET /metrics（§13 Prometheus 文本格式）。
pub async fn metrics(State(state): State<AppState>) -> Response {
    let text = state.metrics.render();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response()
}

/// GET /.well-known/dshc-source.json（§8.4：本 Hub 自身的描述；第三方 source
/// 仍通过服务端配置注册，不自动接入任意互联网地址）。
pub async fn well_known_source(State(state): State<AppState>) -> Json<serde_json::Value> {
    let sources = state
        .catalog
        .sources()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            serde_json::json!({
                "source_id": s.id.as_str(),
                "name": s.display_name,
                "priority": s.priority,
            })
        })
        .collect::<Vec<_>>();
    Json(serde_json::json!({
        "schema_version": 1,
        "source_id": "dshc-hub",
        "name": "DSHC-Hub",
        "base_url": state.cfg.public_base_url,
        "capabilities": ["read"],
        "registered_sources": sources,
    }))
}
