//! 公开查询接口（§8.2）：/plugins、/plugins/{id}、/categories、/sources、/catalog/version。

use axum::extract::{Extension, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sha2::{Digest, Sha256};

use crate::domain::catalog::{CatalogItemId, CatalogQuery, CatalogVersion, SortOrder};
use crate::http::dto::{
    to_detail, to_list_item, CatalogMetaDto, CategoryDto, PageDto, PageMetaDto, PluginDetailDto,
    PluginListItemDto, SourceDto, VersionDto,
};
use crate::http::error::ApiError;
use crate::http::router::AppState;
use crate::http::RequestId;

pub const DEFAULT_LIMIT: usize = 24;
pub const MAX_LIMIT: usize = 100;

/// 查询参数（§8.2）。serde_urlencoded 不支持 Vec 字段，故用 RawQuery
/// 手动解析以支持可重复的 `category` / `source`；未知参数忽略（§8.1）。
#[derive(Debug, Default)]
pub struct PluginListParams {
    pub q: Option<String>,
    pub category: Vec<String>,
    pub source: Vec<String>,
    pub sort: Option<String>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

impl PluginListParams {
    pub fn from_raw(raw: Option<&str>) -> Result<Self, ApiError> {
        let mut params = PluginListParams::default();
        let pairs: Vec<(String, String)> = match raw {
            None | Some("") => vec![],
            Some(r) => serde_urlencoded::from_str(r).map_err(|e| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_query",
                    format!("malformed query string: {e}"),
                    "unknown",
                )
            })?,
        };
        for (k, v) in pairs {
            match k.as_str() {
                "q" => params.q = Some(v),
                "category" => params.category.push(v),
                "source" => params.source.push(v),
                "sort" => params.sort = Some(v),
                "limit" => params.limit = v.parse().ok(),
                "cursor" => params.cursor = Some(v),
                _ => {} // 未知 query 参数默认忽略（§8.1）。
            }
        }
        Ok(params)
    }
}

/// 目录 ETag：基于 catalog version + 发布时间（§8.1 缓存）。
pub fn etag_for(version: &CatalogVersion, generated_at: &chrono::DateTime<chrono::Utc>) -> String {
    let mut h = Sha256::new();
    h.update(version.as_str().as_bytes());
    h.update(generated_at.to_rfc3339().as_bytes());
    format!("\"{}\"", hex::encode(h.finalize()))
}

fn not_modified(headers: &HeaderMap, etag: &str, last_modified: &str) -> bool {
    // N7 复核修复：If-None-Match 存在时按 RFC 7232 忽略 If-Modified-Since。
    if let Some(inm) = headers
        .get(http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        return inm.split(',').any(|s| s.trim() == etag);
    }
    // If-Modified-Since 兜底（审查 L4）。
    if let Some(ims) = headers
        .get(http::header::IF_MODIFIED_SINCE)
        .and_then(|v| v.to_str().ok())
    {
        if let (Ok(ims), Ok(lm)) = (
            httpdate::parse_http_date(ims),
            httpdate::parse_http_date(last_modified),
        ) {
            return ims >= lm;
        }
    }
    false
}

/// GET /api/v1/plugins（§8.2）。
pub async fn list_plugins(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let rid = rid.as_str();
    let params = PluginListParams::from_raw(raw.as_deref()).map_err(|e| e.with_request_id(rid))?;

    let sort = match params.sort.as_deref() {
        Some("featured") | None => SortOrder::Featured,
        Some("relevance") => SortOrder::Relevance,
        Some("updated") => SortOrder::Updated,
        Some("name") => SortOrder::Name,
        // 未知 sort 值默认（§8.1：未知 query 参数默认忽略）。
        Some(_) => SortOrder::Featured,
    };
    let limit = params
        .limit
        .map(|l| l as usize)
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT);

    let query = CatalogQuery {
        q: params.q.clone(),
        categories: params.category.clone(),
        sources: params.source.clone(),
        sort,
        limit,
        cursor: params.cursor.clone(),
    };

    let page = state
        .catalog
        .list(&query)
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?;
    let version = state
        .catalog
        .catalog_version()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "catalog has not been published yet",
                rid,
            )
        })?;
    let published_at = state
        .catalog
        .catalog_published_at()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?
        .unwrap_or_else(chrono::Utc::now);
    let cats = state
        .catalog
        .categories()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?;

    let etag = etag_for(&version, &published_at);
    let last_modified = httpdate::fmt_http_date(published_at.into());
    if not_modified(&headers, &etag, &last_modified) {
        return Ok(StatusCode::NOT_MODIFIED.into_response());
    }

    let data: Vec<PluginListItemDto> = page
        .items
        .iter()
        .map(|item| to_list_item(item, &cats))
        .collect();
    let resp = PageDto {
        data,
        page: PageMetaDto {
            limit,
            next_cursor: page.next_cursor,
        },
        meta: CatalogMetaDto {
            catalog_version: version.as_str().to_string(),
            generated_at: published_at,
        },
    };
    let mut response = Json(resp).into_response();
    response
        .headers_mut()
        .insert(http::header::ETAG, etag.parse().unwrap());
    response
        .headers_mut()
        .insert(http::header::LAST_MODIFIED, last_modified.parse().unwrap());
    Ok(response)
}

/// GET /api/v1/plugins/{id}。
pub async fn get_plugin(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<PluginDetailDto>, ApiError> {
    let rid = rid.as_str();
    let item_id = CatalogItemId::new_public(id);
    let item = state
        .catalog
        .get(&item_id)
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found", "item not found", rid))?;
    let cats = state
        .catalog
        .categories()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?;
    Ok(Json(to_detail(&item, &cats)))
}

/// GET /api/v1/categories。
pub async fn list_categories(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
) -> Result<Json<Vec<CategoryDto>>, ApiError> {
    let rid = rid.as_str();
    let cats = state
        .catalog
        .categories()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?;
    Ok(Json(cats.iter().map(CategoryDto::from).collect()))
}

/// GET /api/v1/sources（公开 source 摘要，§5.5：不含 endpoint/token）。
pub async fn list_sources(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
) -> Result<Json<Vec<SourceDto>>, ApiError> {
    let rid = rid.as_str();
    let sources = state
        .catalog
        .sources()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?;
    Ok(Json(sources.iter().map(SourceDto::from).collect()))
}

/// GET /api/v1/catalog/version。
pub async fn catalog_version(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
) -> Result<Json<VersionDto>, ApiError> {
    let rid = rid.as_str();
    let version = state
        .catalog
        .catalog_version()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "catalog has not been published yet",
                rid,
            )
        })?;
    let generated_at = state
        .catalog
        .catalog_published_at()
        .await
        .map_err(|e| ApiError::from_catalog(e, rid))?
        .unwrap_or_else(chrono::Utc::now);
    Ok(Json(VersionDto {
        catalog_version: version.as_str().to_string(),
        generated_at,
    }))
}
