//! 指标（§13）：Prometheus 文本格式，供 `/metrics` 与 sync 命令使用。

use prometheus::{
    HistogramOpts, HistogramVec, IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry, TextEncoder,
};

#[derive(Debug, Clone)]
pub struct Metrics {
    registry: Registry,
    http_requests_total: IntCounterVec,
    http_request_duration_ms: HistogramVec,
    source_sync_total: IntCounterVec,
    source_sync_failures_total: IntCounterVec,
    catalog_items_published: IntGauge,
    submission_total: IntCounterVec,
    github_rate_limit_remaining: IntGaugeVec,
    catalog_last_success_timestamp: IntGauge,
}

impl Metrics {
    pub fn new() -> Result<Self, String> {
        let registry = Registry::new();

        let http_requests_total = IntCounterVec::new(
            Opts::new("http_requests_total", "Total HTTP requests"),
            &["method", "status"],
        )
        .map_err(|e| e.to_string())?;
        let http_request_duration_ms = HistogramVec::new(
            HistogramOpts::new(
                "http_request_duration_ms",
                "HTTP request duration in milliseconds",
            ),
            &["method"],
        )
        .map_err(|e| e.to_string())?;
        let source_sync_total = IntCounterVec::new(
            Opts::new("source_sync_total", "Total source sync attempts"),
            &["source_id"],
        )
        .map_err(|e| e.to_string())?;
        let source_sync_failures_total = IntCounterVec::new(
            Opts::new("source_sync_failures_total", "Total source sync failures"),
            &["source_id"],
        )
        .map_err(|e| e.to_string())?;
        let catalog_items_published = IntGauge::new(
            "catalog_items_published",
            "Number of items in the published catalog",
        )
        .map_err(|e| e.to_string())?;
        let submission_total = IntCounterVec::new(
            Opts::new("submission_total", "Submission events"),
            &["status"],
        )
        .map_err(|e| e.to_string())?;
        let github_rate_limit_remaining = IntGaugeVec::new(
            Opts::new(
                "github_rate_limit_remaining",
                "GitHub API rate limit remaining (from response headers)",
            ),
            &["endpoint"],
        )
        .map_err(|e| e.to_string())?;
        let catalog_last_success_timestamp = IntGauge::new(
            "catalog_last_success_timestamp",
            "Unix timestamp of the last successful catalog publish",
        )
        .map_err(|e| e.to_string())?;

        for c in [
            Box::new(http_requests_total.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(http_request_duration_ms.clone()),
            Box::new(source_sync_total.clone()),
            Box::new(source_sync_failures_total.clone()),
            Box::new(catalog_items_published.clone()),
            Box::new(submission_total.clone()),
            Box::new(github_rate_limit_remaining.clone()),
            Box::new(catalog_last_success_timestamp.clone()),
        ] {
            registry.register(c).map_err(|e| e.to_string())?;
        }

        Ok(Metrics {
            registry,
            http_requests_total,
            http_request_duration_ms,
            source_sync_total,
            source_sync_failures_total,
            catalog_items_published,
            submission_total,
            github_rate_limit_remaining,
            catalog_last_success_timestamp,
        })
    }

    pub fn http_request(&self, method: &str, status: u16, duration_ms: f64) {
        self.http_requests_total
            .with_label_values(&[method, &status.to_string()])
            .inc();
        self.http_request_duration_ms
            .with_label_values(&[method])
            .observe(duration_ms);
    }

    pub fn source_sync_started(&self, source_id: &str) {
        self.source_sync_total.with_label_values(&[source_id]).inc();
    }

    pub fn source_sync_failed(&self, source_id: &str) {
        self.source_sync_failures_total
            .with_label_values(&[source_id])
            .inc();
    }

    pub fn catalog_published(&self, item_count: usize, now_unix: i64) {
        self.catalog_items_published.set(item_count as i64);
        self.catalog_last_success_timestamp.set(now_unix);
    }

    pub fn submission_event(&self, status: &str) {
        self.submission_total.with_label_values(&[status]).inc();
    }

    pub fn github_rate_limit(&self, endpoint: &str, remaining: i64) {
        self.github_rate_limit_remaining
            .with_label_values(&[endpoint])
            .set(remaining);
    }

    /// 渲染 Prometheus 文本格式。
    pub fn render(&self) -> String {
        let mut out = String::new();
        let encoder = TextEncoder::new();
        let families = self.registry.gather();
        if encoder.encode_utf8(&families, &mut out).is_err() {
            return String::new();
        }
        out
    }
}
