//! 统一 API 错误（§8.1）：`{"error": {"code", "message", "request_id", "details"?}}`。

use axum::http::StatusCode;
use axum::Json;
use serde_json::Value as JsonValue;

use crate::error::{CatalogError, SubmissionError};

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
    pub request_id: String,
    pub details: Option<JsonValue>,
}

impl ApiError {
    pub fn new(
        status: StatusCode,
        code: impl Into<String>,
        message: impl Into<String>,
        request_id: &str,
    ) -> Self {
        ApiError {
            status,
            code: code.into(),
            message: message.into(),
            request_id: request_id.to_string(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: JsonValue) -> Self {
        self.details = Some(details);
        self
    }

    /// 中间件注入 request_id 后覆写错误中的占位值。
    pub fn with_request_id(mut self, request_id: &str) -> Self {
        self.request_id = request_id.to_string();
        self
    }

    pub fn from_catalog(e: CatalogError, request_id: &str) -> Self {
        match e {
            CatalogError::NotFound => ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "item not found",
                request_id,
            ),
            CatalogError::Invalid(msg) => {
                ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", msg, request_id)
            }
            CatalogError::Internal(msg) => {
                // 安全审查 F2/M6：内部错误细节只进日志，响应保持泛化。
                tracing::error!(request_id, error = %msg, "internal error");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "internal server error",
                    request_id,
                )
            }
        }
    }

    pub fn from_submission(e: SubmissionError, request_id: &str) -> Self {
        match e {
            // 人工下架/拒绝项不可重新发布（安全复核：语义上为 409 而非 422）。
            SubmissionError::Invalid { code, message } if code == "hidden_item" => {
                ApiError::new(StatusCode::CONFLICT, code, message, request_id)
            }
            SubmissionError::Invalid { code, message } => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message, request_id)
            }
            SubmissionError::Duplicate { existing_id } => ApiError::new(
                StatusCode::CONFLICT,
                "duplicate_submission",
                "a submission for this repository already exists",
                request_id,
            )
            .with_details(serde_json::json!({ "existing_submission_id": existing_id.as_str() })),
            SubmissionError::NotFound => ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "submission not found",
                request_id,
            ),
            SubmissionError::Forbidden => ApiError::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                "you do not have permission to perform this action",
                request_id,
            ),
            SubmissionError::Internal(msg) => {
                // 安全复核：内部错误细节只进日志，响应保持泛化。
                tracing::error!(request_id, error = %msg, "internal error");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "internal server error",
                    request_id,
                )
            }
        }
    }
}

impl axum::response::IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        let mut body = serde_json::json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "request_id": self.request_id,
            }
        });
        if let Some(details) = self.details {
            body["error"]["details"] = details;
        }
        (self.status, Json(body)).into_response()
    }
}

/// JSON 解析失败 → 统一 400（§8.1）。
pub fn json_rejection(rej: axum::extract::rejection::JsonRejection, request_id: &str) -> ApiError {
    let message = match rej {
        axum::extract::rejection::JsonRejection::JsonDataError(e) => e.body_text(),
        axum::extract::rejection::JsonRejection::JsonSyntaxError(e) => e.body_text(),
        other => other.body_text(),
    };
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_json", message, request_id)
}

/// Query 解析失败 → 统一 400。
pub fn query_rejection(
    rej: axum::extract::rejection::QueryRejection,
    request_id: &str,
) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_query",
        rej.body_text(),
        request_id,
    )
}

/// 支持 `Result<Query<T>, ApiError>` 提取（request_id 由 handler 覆写）。
impl From<axum::extract::rejection::QueryRejection> for ApiError {
    fn from(rej: axum::extract::rejection::QueryRejection) -> Self {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            rej.body_text(),
            "unknown",
        )
    }
}
