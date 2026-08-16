//! DSHC-Hub 服务端库入口。二进制 `dshc-hub`（serve / sync）见 `main.rs`。

pub mod adapters;
pub mod application;
pub mod config;
pub mod domain;
pub mod error;
pub mod http;
pub mod observability;

use std::sync::Arc;

use crate::adapters::github::GithubClient;
use crate::adapters::in_memory_catalog::InMemoryCatalog;
use crate::application::catalog_service::{CatalogQueries, CatalogService};
use crate::application::github_gateway::GithubGateway;
use crate::application::repository::CatalogRepository;
use crate::application::submission_service::{GuidanceSpec, SubmissionCommands, SubmissionService};
use crate::application::sync_service::SyncService;
use crate::application::time::{Clock, UtcClock};
use crate::config::Config;
use crate::domain::catalog::SourceId;
use crate::http::auth::AuthManager;
use crate::http::router::{build_router, AppState};
use crate::observability::Metrics;

/// 存储选择（§15）：`DSHC_HUB_DATABASE_URL` 已配置 → PostgreSQL（D6）；
/// 否则 in-memory（仅开发/测试，生产必须配置数据库）。
pub async fn build_repository(cfg: &Config) -> Result<Arc<dyn CatalogRepository>, String> {
    #[cfg(feature = "postgres")]
    if let Some(url) = &cfg.database_url {
        tracing::info!("using postgres repository");
        return Ok(Arc::new(
            adapters::postgres_catalog::PostgresCatalog::connect(url)
                .await
                .map_err(|e| e.to_string())?,
        ));
    }
    tracing::warn!(
        "DSHC_HUB_DATABASE_URL not set; using in-memory repository (dev only, see docs §15)"
    );
    Ok(Arc::new(InMemoryCatalog::new()))
}

/// 构建 HTTP 应用状态与 router。
pub async fn build_app(
    cfg: Arc<Config>,
    repo: Arc<dyn CatalogRepository>,
) -> Result<axum::Router, String> {
    let metrics = Arc::new(Metrics::new().map_err(|e| e.to_string())?);
    let clock: Arc<dyn Clock> = Arc::new(UtcClock);
    let github_client = Arc::new(
        GithubClient::new(
            cfg.github_token.clone(),
            metrics.clone(),
            None,
            None,
            None,
            cfg.max_manifest_bytes,
        )
        .map_err(|e| e.to_string())?,
    );
    let github: Arc<dyn GithubGateway> = github_client.clone();

    let guidance: Vec<GuidanceSpec> = cfg
        .sources
        .iter()
        .filter_map(|s| {
            let g = s.guidance.as_ref()?;
            Some(GuidanceSpec {
                source_id: SourceId::new(s.id.clone()),
                display_name: s.display_name.clone(),
                url: g.url.clone(),
                template_kind: g.template_kind.clone(),
                template: g.template.clone(),
            })
        })
        .collect();

    let catalog: Arc<dyn CatalogQueries> = Arc::new(CatalogService::new(repo.clone()));
    let submissions: Arc<dyn SubmissionCommands> = Arc::new(SubmissionService::new(
        repo,
        github,
        clock,
        metrics.clone(),
        guidance,
    ));

    let state = AppState::new(
        cfg,
        catalog,
        submissions,
        Arc::new(AuthManager::new(github_client)),
        metrics,
    );
    Ok(build_router(state))
}

/// 构建 sync 服务（§4.1 `dshc-hub sync` 使用）。
pub fn build_sync_service(repo: Arc<dyn CatalogRepository>, metrics: Arc<Metrics>) -> SyncService {
    SyncService::new(repo, Arc::new(UtcClock), metrics)
}

pub use crate::domain::source::SourceReader;

/// 从配置构建 JSON feed source readers（D4）。
pub fn build_source_readers(cfg: &Config) -> Result<Vec<Box<dyn SourceReader>>, String> {
    let descriptors = cfg.source_descriptors().map_err(|e| e.to_string())?;
    let mut readers = Vec::new();
    for desc in descriptors {
        let reader = adapters::http_json_source::HttpJsonSource::new(
            desc,
            cfg.max_source_body_bytes,
            cfg.max_redirects,
            cfg.fetch_timeout,
        )
        .map_err(|e| e.to_string())?;
        readers.push(Box::new(reader) as Box<dyn SourceReader>);
    }
    Ok(readers)
}
