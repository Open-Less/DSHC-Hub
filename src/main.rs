//! DSHC-Hub 二进制入口（§4.1）：`dshc-hub serve` / `dshc-hub sync [--source]`。

use std::sync::Arc;

use clap::{Parser, Subcommand};
use tracing::{error, info};

use dshc_hub::config::{rust_log_filter, Config};
use dshc_hub::domain::catalog::SourceId;
use dshc_hub::observability::Metrics;

#[derive(Parser)]
#[command(name = "dshc-hub", version, about = "DSHC plugin marketplace backend")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 启动 HTTP API（§4.1）。
    Serve,
    /// 执行一次同步（§4.1；由外部 scheduler 触发）。
    Sync {
        /// 只同步指定 source。
        #[arg(long)]
        source: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(rust_log_filter())),
        )
        .init();

    let mut cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            error!("{e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = cfg.load_sources() {
        error!("{e}");
        std::process::exit(2);
    }

    match cli.command {
        Commands::Serve => serve(cfg).await,
        Commands::Sync { source } => sync(cfg, source).await,
    }
}

async fn serve(cfg: Config) {
    let cfg = Arc::new(cfg);
    let repo = match dshc_hub::build_repository(&cfg).await {
        Ok(r) => r,
        Err(e) => {
            error!("repository init failed: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = repo
        .ensure_sources(&cfg.source_descriptors().unwrap_or_default())
        .await
    {
        error!("cannot register sources: {e}");
        std::process::exit(1);
    }

    let app = match dshc_hub::build_app(cfg.clone(), repo).await {
        Ok(a) => a,
        Err(e) => {
            error!("app build failed: {e}");
            std::process::exit(1);
        }
    };

    let listener = match tokio::net::TcpListener::bind(&cfg.http_bind).await {
        Ok(l) => l,
        Err(e) => {
            error!("cannot bind {}: {e}", cfg.http_bind);
            std::process::exit(1);
        }
    };
    info!("dshc-hub serving on {}", cfg.http_bind);
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        error!("server error: {e}");
        std::process::exit(1);
    }
}

async fn sync(cfg: Config, source: Option<String>) {
    let repo = match dshc_hub::build_repository(&cfg).await {
        Ok(r) => r,
        Err(e) => {
            error!("repository init failed: {e}");
            std::process::exit(1);
        }
    };
    let descriptors = match cfg.source_descriptors() {
        Ok(d) => d,
        Err(e) => {
            error!("{e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = repo.ensure_sources(&descriptors).await {
        error!("cannot register sources: {e}");
        std::process::exit(1);
    }

    let readers = match dshc_hub::build_source_readers(&cfg) {
        Ok(r) => r,
        Err(e) => {
            error!("cannot build source readers: {e}");
            std::process::exit(2);
        }
    };
    if readers.is_empty() {
        error!("no sources configured in {}", cfg.source_config.display());
        std::process::exit(1);
    }

    let metrics = match Metrics::new() {
        Ok(m) => Arc::new(m),
        Err(e) => {
            error!("metrics init failed: {e}");
            std::process::exit(1);
        }
    };
    let sync_service = dshc_hub::build_sync_service(repo, metrics);
    let only = source.map(SourceId::new);
    let report = match sync_service.run_sync(&readers, only.as_ref()).await {
        Ok(r) => r,
        Err(e) => {
            error!("sync failed: {e}");
            std::process::exit(1);
        }
    };

    // 汇总输出（§4.1：同步失败/重试/发布都有明确的任务记录）。
    for s in &report.per_source {
        match (&s.error, s.ok) {
            (Some(e), _) => error!("source {} failed: {} ({})", s.source_id, e.code, e.message),
            (None, true) => info!(
                "source {} ok: {} items ({}ms)",
                s.source_id, s.items_count, s.duration_ms
            ),
            _ => {}
        }
    }
    match &report.catalog_version {
        Some(v) => info!("catalog published: {v}"),
        None => info!("catalog unchanged (no successful snapshots)"),
    }

    let succeeded = report.per_source.iter().any(|s| s.ok);
    if !succeeded {
        error!("all sources failed; last-known-good preserved");
        std::process::exit(1);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutting down");
}
