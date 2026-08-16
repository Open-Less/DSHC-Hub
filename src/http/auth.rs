//! GitHub OAuth（D3）与会话管理。token 只用于身份确认（§12.3），
//! OAuth token 永不进入日志；session 存于内存（v1，重启失效，见 §16 M3）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::adapters::github::GithubClient;
use crate::domain::submission::{Actor, ActorRole};
use crate::error::OAuthError;
use crate::http::error::ApiError;
use crate::http::router::AppState;

pub const SESSION_COOKIE: &str = "dshc_hub_session";

#[derive(Debug, Clone)]
pub struct SessionUser {
    pub login: String,
    pub id: u64,
}

#[derive(Debug, Clone)]
struct Session {
    user: SessionUser,
    expires_at: u64, // unix seconds
}

#[derive(Debug, Clone)]
pub struct AuthManager {
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    oauth_states: Arc<Mutex<HashMap<String, u64>>>,
    github: Arc<GithubClient>,
}

impl AuthManager {
    pub fn new(github: Arc<GithubClient>) -> Self {
        AuthManager {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            oauth_states: Arc::new(Mutex::new(HashMap::new())),
            github,
        }
    }

    /// 生成 OAuth authorize URL + state + 预认证 nonce（安全审查 M4：
    /// state 与预认证 cookie 绑定，防止登录 CSRF）。state 过期 10 分钟。
    pub async fn begin_login(&self, client_id: &str) -> (String, String, String) {
        let state = uuid::Uuid::new_v4().simple().to_string();
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let now = now_secs();
        {
            let mut states = self.oauth_states.lock().await;
            states.insert(format!("{state}:{nonce}"), now);
            states.retain(|_, created| now - *created < 600);
        }
        let url = format!(
            "https://github.com/login/oauth/authorize?client_id={client_id}&scope=read:user&state={state}"
        );
        (url, state, nonce)
    }

    /// code + state → session token。
    pub async fn complete_login(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
        state: &str,
        nonce: &str,
        session_ttl: Duration,
    ) -> Result<String, OAuthError> {
        let now = now_secs();
        let key = format!("{state}:{nonce}");
        let valid = {
            let states = self.oauth_states.lock().await;
            match states.get(&key) {
                Some(created) => now - *created < 600,
                None => false,
            }
        };
        if !valid {
            return Err(OAuthError::StateMismatch);
        }
        self.oauth_states.lock().await.remove(&key);

        let token = self
            .github
            .exchange_code(client_id, client_secret, code)
            .await?;
        let user = self.github.oauth_user(&token).await?;

        let session_token = uuid::Uuid::new_v4().simple().to_string();
        let expires_at = now + session_ttl.as_secs();
        self.sessions.lock().await.insert(
            session_token.clone(),
            Session {
                user: SessionUser {
                    login: user.login,
                    id: user.id,
                },
                expires_at,
            },
        );
        Ok(session_token)
    }

    pub async fn resolve(&self, token: &str) -> Option<SessionUser> {
        let mut sessions = self.sessions.lock().await;
        let now = now_secs();
        sessions.retain(|_, s| s.expires_at > now);
        sessions.get(token).map(|s| s.user.clone())
    }

    pub async fn logout(&self, token: &str) {
        self.sessions.lock().await.remove(token);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 从请求提取当前用户 token（Authorization: Bearer 或 cookie）。
pub fn extract_token(auth_header: Option<&str>, cookie_header: Option<&str>) -> Option<String> {
    if let Some(h) = auth_header {
        if let Some(rest) = h.strip_prefix("Bearer ") {
            let rest = rest.trim();
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    if let Some(cookies) = cookie_header {
        for pair in cookies.split(';') {
            let pair = pair.trim();
            if let Some(value) = pair.strip_prefix(&format!("{SESSION_COOKIE}=")) {
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

/// 当前操作者：管理员 token 优先，其次 GitHub 会话。
pub async fn current_actor(
    auth: &AuthManager,
    admin_token: Option<&str>,
    auth_header: Option<&str>,
    cookie_header: Option<&str>,
) -> Result<Actor, ApiError> {
    let token = extract_token(auth_header, cookie_header);
    match token {
        Some(t) => {
            if let Some(admin) = admin_token {
                // 安全审查 minor 1：常数时间比较。
                use subtle::ConstantTimeEq;
                if t.as_bytes().ct_eq(admin.as_bytes()).into() {
                    return Ok(Actor {
                        id: "admin".into(),
                        role: ActorRole::Admin,
                    });
                }
            }
            match auth.resolve(&t).await {
                Some(user) => Ok(Actor {
                    id: format!("github:{}", user.login),
                    role: ActorRole::User,
                }),
                None => Err(no_session()),
            }
        }
        None => Err(no_session()),
    }
}

pub fn no_session() -> ApiError {
    // request_id 由调用方补上（此函数无上下文）。
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "authentication_required",
        "GitHub login is required",
        "unknown",
    )
}

#[derive(Debug, Deserialize)]
pub struct OAuthCallbackParams {
    pub code: String,
    pub state: String,
}

/// GET /api/v1/auth/github/login → 302 跳转 GitHub。
pub async fn oauth_login(
    State(state): State<AppState>,
) -> Result<axum::response::Response, ApiError> {
    let client_id = state.cfg.github_oauth_client_id.as_deref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "oauth_not_configured",
            "GitHub OAuth is not configured on this server",
            "unknown",
        )
    })?;
    let (url, _state, nonce) = state.auth.begin_login(client_id).await;
    // 预认证 nonce cookie（安全审查 M4）：callback 必须同时匹配 state 与 nonce。
    let mut resp = Redirect::temporary(&url).into_response();
    let secure = if state.cfg.public_base_url.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "dshc_hub_oauth_nonce={nonce}; HttpOnly; Path=/; Max-Age=600; SameSite=Lax{secure}"
    );
    resp.headers_mut()
        .insert(http::header::SET_COOKIE, cookie.parse().unwrap());
    Ok(resp)
}

/// GET /api/v1/auth/github/callback?code&state → 设置 cookie 并跳回。
pub async fn oauth_callback(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<OAuthCallbackParams>,
) -> Result<impl IntoResponse, ApiError> {
    let cfg = &state.cfg;
    let client_id = cfg
        .github_oauth_client_id
        .as_deref()
        .ok_or_else(oauth_not_configured)?;
    let client_secret = cfg
        .github_oauth_client_secret
        .as_deref()
        .ok_or_else(oauth_not_configured)?;
    // 安全审查 M4：预认证 nonce 必须来自浏览器 cookie，与 state 绑定。
    let nonce = headers
        .get(http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|cookies| {
            cookies.split(';').find_map(|pair| {
                let pair = pair.trim();
                pair.strip_prefix("dshc_hub_oauth_nonce=")
                    .map(|v| v.to_string())
            })
        })
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "oauth_state_mismatch",
                "OAuth state does not match",
                "unknown",
            )
        })?;
    let token = state
        .auth
        .complete_login(
            client_id,
            client_secret,
            &params.code,
            &params.state,
            &nonce,
            cfg.session_ttl,
        )
        .await
        .map_err(|e| match e {
            OAuthError::StateMismatch => ApiError::new(
                StatusCode::BAD_REQUEST,
                "oauth_state_mismatch",
                "OAuth state does not match",
                "unknown",
            ),
            OAuthError::NotConfigured => oauth_not_configured(),
            other => ApiError::new(
                StatusCode::BAD_GATEWAY,
                "oauth_failed",
                other.to_string(),
                "unknown",
            ),
        })?;

    let max_age = cfg.session_ttl.as_secs();
    let secure = if cfg.public_base_url.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let mut resp = Redirect::temporary(&cfg.public_base_url.to_string()).into_response();
    let cookie = format!(
        "{SESSION_COOKIE}={token}; HttpOnly; Path=/; Max-Age={max_age}; SameSite=Lax{secure}"
    );
    resp.headers_mut()
        .insert(http::header::SET_COOKIE, cookie.parse().unwrap());
    Ok(resp)
}

/// POST /api/v1/auth/logout。
pub async fn logout(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if let Some(token) = extract_token(
        headers
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        headers
            .get(http::header::COOKIE)
            .and_then(|v| v.to_str().ok()),
    ) {
        state.auth.logout(&token).await;
    }
    StatusCode::NO_CONTENT
}

fn oauth_not_configured() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "oauth_not_configured",
        "GitHub OAuth is not configured on this server",
        "unknown",
    )
}
