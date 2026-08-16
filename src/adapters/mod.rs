//! Adapter 层（§4.1 架构图）：SourceReader / GitHub / 存储。HTTP 层不直接
//! 依赖 reqwest；source adapter 不直接构造 Axum response（§10 依赖边界）。

pub mod github;
pub mod guidance_target;
pub mod http_json_source;
pub mod in_memory_catalog;

#[cfg(feature = "postgres")]
pub mod postgres_catalog;
