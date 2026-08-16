//! HTTP 层（§8）：只依赖 application module 的接口（§10.1），不直接依赖
//! reqwest / SQL / source adapter。

pub mod auth;
pub mod dto;
pub mod error;
pub mod health;
pub mod plugins;
pub mod rate_limit;
pub mod router;
pub mod submissions;

/// request_id（§8.1 统一错误响应）；由 router 中间件注入。
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

impl RequestId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
