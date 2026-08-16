//! 目录查询服务（§10.1 CatalogQueries seam）：HTTP 层只依赖该 interface。

use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::application::repository::{CatalogRepository, SyncRun};
use crate::domain::catalog::{
    CatalogItem, CatalogItemId, CatalogItemStatus, CatalogPage, CatalogQuery, CatalogVersion,
    SourceId,
};
use crate::domain::category::Category;
use crate::domain::source::SourceDescriptor;
use crate::error::CatalogError;

#[async_trait::async_trait]
pub trait CatalogQueries: Send + Sync {
    async fn list(&self, query: &CatalogQuery) -> Result<CatalogPage, CatalogError>;
    async fn get(&self, id: &CatalogItemId) -> Result<Option<CatalogItem>, CatalogError>;
    async fn categories(&self) -> Result<Vec<Category>, CatalogError>;
    async fn sources(&self) -> Result<Vec<SourceDescriptor>, CatalogError>;
    async fn catalog_version(&self) -> Result<Option<CatalogVersion>, CatalogError>;
    async fn catalog_published_at(&self) -> Result<Option<DateTime<Utc>>, CatalogError>;
    async fn ready(&self) -> Result<bool, CatalogError>;
    /// 最近同步任务（含跨 source 合并冲突，§7.2 第 7 条）。
    async fn sync_runs(&self, limit: usize) -> Result<Vec<SyncRun>, CatalogError>;
}

pub struct CatalogService {
    repo: Arc<dyn CatalogRepository>,
}

impl CatalogService {
    pub fn new(repo: Arc<dyn CatalogRepository>) -> Self {
        CatalogService { repo }
    }

    fn internal(e: crate::error::RepositoryError) -> CatalogError {
        match e {
            crate::error::RepositoryError::Invalid(msg) => CatalogError::Invalid(msg),
            crate::error::RepositoryError::NotFound(msg) => CatalogError::Invalid(msg),
            other => CatalogError::Internal(other.to_string()),
        }
    }
}

#[async_trait::async_trait]
impl CatalogQueries for CatalogService {
    async fn list(&self, query: &CatalogQuery) -> Result<CatalogPage, CatalogError> {
        if query.limit == 0 || query.limit > 100 {
            return Err(CatalogError::Invalid(
                "limit must be between 1 and 100".into(),
            ));
        }
        self.repo
            .list_published(query)
            .await
            .map_err(Self::internal)
    }

    async fn get(&self, id: &CatalogItemId) -> Result<Option<CatalogItem>, CatalogError> {
        self.repo.get_published(id).await.map_err(Self::internal)
    }

    async fn categories(&self) -> Result<Vec<Category>, CatalogError> {
        self.repo.categories().await.map_err(Self::internal)
    }

    async fn sources(&self) -> Result<Vec<SourceDescriptor>, CatalogError> {
        self.repo.sources().await.map_err(Self::internal)
    }

    async fn catalog_version(&self) -> Result<Option<CatalogVersion>, CatalogError> {
        self.repo.catalog_version().await.map_err(Self::internal)
    }

    async fn catalog_published_at(&self) -> Result<Option<DateTime<Utc>>, CatalogError> {
        self.repo
            .catalog_published_at()
            .await
            .map_err(Self::internal)
    }

    async fn ready(&self) -> Result<bool, CatalogError> {
        self.repo.ready().await.map_err(Self::internal)
    }

    async fn sync_runs(&self, limit: usize) -> Result<Vec<SyncRun>, CatalogError> {
        self.repo.sync_runs(limit).await.map_err(Self::internal)
    }
}

/// 过滤出可见条目：hidden/rejected 不进入公开查询（§8.2 / §12.3）。
pub fn is_publicly_visible(item: &CatalogItem) -> bool {
    matches!(item.status, CatalogItemStatus::Published)
}

#[allow(dead_code)]
fn _assert_source(_s: &SourceId) {}
