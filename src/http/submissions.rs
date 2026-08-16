//! 提交接口（§8.3 / §9）：POST /submissions、状态查询、转交引导、
//! 管理审核端点（§12.3 角色检查 + audit）。

use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;

use crate::domain::catalog::CatalogItemId;
use crate::domain::submission::{Actor, ActorRole, SubmissionId, SubmissionStatus, SubmitPlugin};
use crate::http::auth::current_actor;
use crate::http::dto::{
    ForwardDto, SourceDto, SubmissionDto, SubmissionReceiptDto, SubmissionTargetDto,
};
use crate::http::error::ApiError;
use crate::http::router::AppState;
use crate::http::RequestId;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 速率限制键：actor + 客户端 IP（§8.3 每用户/每 IP）。
fn rate_key(actor: &Actor, headers: &HeaderMap) -> String {
    let ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    format!("{}:{ip}", actor.id)
}

/// 提交链路（POST）统一速率限制（审查 L6）。
async fn enforce_submission_rate_limit(
    state: &AppState,
    actor: &Actor,
    headers: &HeaderMap,
    rid: &str,
) -> Result<(), ApiError> {
    if let Err(retry_after) = state
        .rate_limiter
        .check(&rate_key(actor, headers), now_secs())
        .await
    {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many requests; try again later",
            rid,
        )
        .with_details(serde_json::json!({ "retry_after_seconds": retry_after })));
    }
    Ok(())
}

/// 统一 body 提取：Json<T> 失败 → ApiError（含 request_id，§8.1）。
pub struct JsonBody<T>(pub T);

#[async_trait::async_trait]
impl<S, T> axum::extract::FromRequest<S> for JsonBody<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(
        req: axum::http::Request<axum::body::Body>,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let rid = req
            .extensions()
            .get::<RequestId>()
            .map(|r| r.as_str().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let json = axum::Json::<T>::from_request(req, state)
            .await
            .map_err(|rej| crate::http::error::json_rejection(rej, &rid))?;
        Ok(JsonBody(json.0))
    }
}

/// 从请求提取 actor（会话或管理员 token）。
async fn actor_from(state: &AppState, headers: &HeaderMap) -> Result<Actor, ApiError> {
    current_actor(
        &state.auth,
        state.cfg.admin_token.as_deref(),
        headers
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        headers
            .get(http::header::COOKIE)
            .and_then(|v| v.to_str().ok()),
    )
    .await
}

fn rid_of(rid: &RequestId) -> &str {
    rid.as_str()
}

/// POST /api/v1/submissions（身份绑定 + 幂等键 + 速率限制，§8.3）。
pub async fn create_submission(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    JsonBody(cmd): JsonBody<SubmitPlugin>,
) -> Result<Json<SubmissionReceiptDto>, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    enforce_submission_rate_limit(&state, &actor, &headers, rid).await?;

    let receipt = state
        .submissions
        .submit(&actor, &cmd)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    let view = state
        .submissions
        .get_status(&receipt.submission_id, &actor)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(Json(SubmissionReceiptDto {
        submission: SubmissionDto::from(&view.submission),
        status: receipt.status,
        duplicate: receipt.duplicate,
    }))
}

/// GET /api/v1/submissions/{id}（仅本人或管理员）。
pub async fn get_submission(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SubmissionDto>, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    let view = state
        .submissions
        .get_status(&SubmissionId::new(id), &actor)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(Json(SubmissionDto::from(&view.submission)))
}

/// POST /api/v1/submissions/{id}（用户在 needs_changes 后重新提交）。
pub async fn update_submission(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
    JsonBody(cmd): JsonBody<SubmitPlugin>,
) -> Result<Json<SubmissionReceiptDto>, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    enforce_submission_rate_limit(&state, &actor, &headers, rid).await?;
    let receipt = state
        .submissions
        .update(&SubmissionId::new(id), &actor, &cmd)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    let view = state
        .submissions
        .get_status(&receipt.submission_id, &actor)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(Json(SubmissionReceiptDto {
        submission: SubmissionDto::from(&view.submission),
        status: receipt.status,
        duplicate: receipt.duplicate,
    }))
}

/// POST /api/v1/submissions/{id}/forward（D7 引导，不自动转交）。
pub async fn forward_submission(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ForwardDto>, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    enforce_submission_rate_limit(&state, &actor, &headers, rid).await?;
    let payload = state
        .submissions
        .forward(&SubmissionId::new(id), &actor)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(Json(ForwardDto {
        target_source_id: payload.target_source_id.as_str().to_string(),
        target_url: payload.target_url,
        content: payload.content,
        content_kind: payload.content_kind,
    }))
}

/// GET /api/v1/submission-targets（公开能力摘要）。
pub async fn submission_targets(
    State(state): State<AppState>,
) -> Result<Json<Vec<SubmissionTargetDto>>, ApiError> {
    let specs = state.submissions.list_guidance_targets().await;
    Ok(Json(
        specs
            .iter()
            .map(|s| SubmissionTargetDto {
                source_id: s.source_id.as_str().to_string(),
                display_name: s.display_name.clone(),
                url: s.url.clone(),
                template_kind: s.template_kind.clone(),
                capabilities: vec!["read".to_string()],
            })
            .collect(),
    ))
}

// ---- admin（§12.3：角色检查 + audit）----

#[derive(Debug, Deserialize)]
pub struct ReasonBody {
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SubmissionListParams {
    pub status: Option<String>,
}

fn parse_status(s: Option<&str>) -> Option<SubmissionStatus> {
    match s {
        Some("received") => Some(SubmissionStatus::Received),
        Some("validated") => Some(SubmissionStatus::Validated),
        Some("awaiting_review") => Some(SubmissionStatus::AwaitingReview),
        Some("accepted") => Some(SubmissionStatus::Accepted),
        Some("published") => Some(SubmissionStatus::Published),
        Some("rejected") => Some(SubmissionStatus::Rejected),
        Some("needs_changes") => Some(SubmissionStatus::NeedsChanges),
        _ => None,
    }
}

/// GET /api/v1/admin/submissions?status=…
pub async fn admin_list_submissions(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Query(params): Query<SubmissionListParams>,
) -> Result<Json<Vec<SubmissionDto>>, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    let subs = state
        .submissions
        .list(&actor, parse_status(params.status.as_deref()))
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(Json(subs.iter().map(SubmissionDto::from).collect()))
}

/// POST /api/v1/admin/submissions/{id}/accept
pub async fn admin_accept(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    state
        .submissions
        .accept(&SubmissionId::new(id), &actor)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/v1/admin/submissions/{id}/reject
pub async fn admin_reject(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<ReasonBody>,
) -> Result<StatusCode, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    let reason = body.reason.unwrap_or_default();
    state
        .submissions
        .reject(&SubmissionId::new(id), &actor, &reason)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/v1/admin/submissions/{id}/needs-changes
pub async fn admin_needs_changes(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<ReasonBody>,
) -> Result<StatusCode, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    let reason = body.reason.unwrap_or_default();
    state
        .submissions
        .needs_changes(&SubmissionId::new(id), &actor, &reason)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/v1/admin/submissions/{id}/publish
pub async fn admin_publish(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    let item_id = state
        .submissions
        .publish_submission(&SubmissionId::new(id), &actor)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(Json(
        serde_json::json!({ "catalog_item_id": item_id.as_str() }),
    ))
}

/// POST /api/v1/admin/plugins/{id}/hide（soft state，§12.3）。
pub async fn admin_hide(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    state
        .submissions
        .hide(&CatalogItemId::new_public(id), &actor)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/v1/admin/plugins/{id}/unhide
pub async fn admin_unhide(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    state
        .submissions
        .unhide(&CatalogItemId::new_public(id), &actor)
        .await
        .map_err(|e| ApiError::from_submission(e, rid))?;
    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/v1/admin/sync-runs?limit=N（§7.2 第 7 条冲突诊断可见性）。
pub async fn admin_sync_runs(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    Query(params): Query<SyncRunsParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    if actor.role != ActorRole::Admin {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "admin role required",
            rid,
        ));
    }
    let limit = params.limit.unwrap_or(20).clamp(1, 200) as usize;
    let runs = state
        .catalog
        .sync_runs(limit)
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?;
    Ok(Json(serde_json::json!({ "data": runs })))
}

#[derive(Debug, Deserialize)]
pub struct SyncRunsParams {
    pub limit: Option<u32>,
}

/// GET /api/v1/admin/sources（含健康状态，§13）。
pub async fn admin_sources(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
) -> Result<Json<Vec<SourceDto>>, ApiError> {
    let rid = rid_of(&rid);
    let actor = actor_from(&state, &headers)
        .await
        .map_err(|e| e.with_request_id(rid))?;
    if actor.role != ActorRole::Admin {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "admin role required",
            rid,
        ));
    }
    let sources = state
        .catalog
        .sources()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?;
    Ok(Json(sources.iter().map(SourceDto::from).collect()))
}
