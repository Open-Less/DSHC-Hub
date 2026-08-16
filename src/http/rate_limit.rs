//! 固定窗口速率限制（§8.3：每用户/每 IP）。内存实现，v1 适用；
//! 多实例部署时需迁移到共享存储。

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub struct RateLimiter {
    windows: Arc<Mutex<HashMap<String, (u64, u32)>>>, // key -> (window_start_secs, count)
    window_seconds: u64,
    max_requests: u32,
}

impl RateLimiter {
    pub fn new(window_seconds: u64, max_requests: u32) -> Self {
        // 配置健壮性（安全审查 minor 2）：window 至少 1 秒、配额至少 1，避免除零。
        let window_seconds = window_seconds.max(1);
        let max_requests = max_requests.max(1);
        RateLimiter {
            windows: Arc::new(Mutex::new(HashMap::new())),
            window_seconds,
            max_requests,
        }
    }

    /// 通过返回 Ok(remaining)；被限流返回 Err(SecondsUntilRetry)。
    pub async fn check(&self, key: &str, now_secs: u64) -> Result<u32, u64> {
        let mut windows = self.windows.lock().await;
        let window = now_secs / self.window_seconds;
        let entry = windows.entry(key.to_string()).or_insert((window, 0));
        if entry.0 != window {
            *entry = (window, 0);
        }
        if entry.1 >= self.max_requests {
            let retry_after = (window + 1) * self.window_seconds - now_secs;
            return Err(retry_after.max(1));
        }
        entry.1 += 1;
        Ok(self.max_requests - entry.1)
    }

    /// 清理过期窗口（避免无限增长）。
    pub async fn prune(&self, now_secs: u64) {
        let mut windows = self.windows.lock().await;
        windows.retain(|_, (w, _)| now_secs / self.window_seconds - *w <= 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn limits_and_resets() {
        let limiter = RateLimiter::new(60, 3);
        assert!(limiter.check("k", 100).await.is_ok());
        assert!(limiter.check("k", 100).await.is_ok());
        assert!(limiter.check("k", 100).await.is_ok());
        let err = limiter.check("k", 100).await;
        assert!(err.is_err());
        // 新窗口重置。
        assert!(limiter.check("k", 100 + 60).await.is_ok());
        // 不同 key 独立。
        assert!(limiter.check("other", 100).await.is_ok());
    }
}
