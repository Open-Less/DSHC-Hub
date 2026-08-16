//! Repository seam（§10.2）：真实 PostgreSQL adapter 与 in-memory fake 必须
//! 实现同一 interface；HTTP handler 不得用 SQL 旁路 repository。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::catalog::{
    CatalogItem, CatalogItemId, CatalogItemStatus, CatalogPage, CatalogQuery, CatalogVersion,
    MergeConflict, SourceId,
};
use crate::domain::category::Category;
use crate::domain::identity::PluginIdentity;
use crate::domain::source::{PublicSourceError, SourceDescriptor};
use crate::domain::submission::{AuditEvent, Submission, SubmissionId, SubmissionStatus};
use crate::error::RepositoryError;

/// 一次成功同步的快照元数据（§6.2 / §11 `source_snapshots`）。
#[derive(Debug, Clone)]
pub struct SnapshotMeta {
    pub revision: String,
    pub content_digest: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub fetched_at: DateTime<Utc>,
    pub diagnostics: Vec<crate::domain::submission::Diagnostic>,
}

/// 某个 source 的 last-known-good 快照（§4.2：失败保留上次成功快照）。
#[derive(Debug, Clone)]
pub struct StoredSnapshot {
    pub source_id: SourceId,
    pub meta: SnapshotMeta,
    /// 内部候选项（status 为 Pending，未发布）。
    pub items: Vec<CatalogItem>,
}

/// 一次同步任务记录（§11 `sync_runs`）。`conflicts` 为本次同步跨 source
/// 合并冲突（§7.2 第 7 条，供维护者处理）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRun {
    pub id: String,
    pub source_id: SourceId,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: String,
    pub error_summary: Option<String>,
    pub items_count: usize,
    #[serde(default)]
    pub conflicts: Vec<MergeConflict>,
}

#[async_trait::async_trait]
pub trait CatalogRepository: Send + Sync {
    /// 注册/更新 source 描述符（来自服务端配置，§15）。
    async fn ensure_sources(&self, sources: &[SourceDescriptor]) -> Result<(), RepositoryError>;

    /// 保存某 source 的一次成功快照（写入 last-known-good 存储）。
    async fn begin_snapshot(
        &self,
        source: &SourceId,
        meta: &SnapshotMeta,
        items: Vec<CatalogItem>,
    ) -> Result<String, RepositoryError>;

    /// 用给定候选项原子替换整个已发布目录并推进 catalog version（§11 事务发布）。
    async fn publish(&self, items: &[CatalogItem]) -> Result<CatalogVersion, RepositoryError>;

    /// 当前全部 last-known-good 快照（含失败 source 的上次成功快照）。
    async fn current_snapshots(&self) -> Result<Vec<StoredSnapshot>, RepositoryError>;

    async fn list_published(&self, query: &CatalogQuery) -> Result<CatalogPage, RepositoryError>;

    async fn get_published(
        &self,
        id: &CatalogItemId,
    ) -> Result<Option<CatalogItem>, RepositoryError>;

    async fn find_identity(
        &self,
        identity: &PluginIdentity,
    ) -> Result<Option<CatalogItem>, RepositoryError>;

    async fn categories(&self) -> Result<Vec<Category>, RepositoryError>;

    async fn sources(&self) -> Result<Vec<SourceDescriptor>, RepositoryError>;

    /// 记录单 source 同步结果（健康状态，§13）。
    async fn set_source_sync_result(
        &self,
        source_id: &SourceId,
        result: Result<SnapshotMeta, PublicSourceError>,
    ) -> Result<(), RepositoryError>;

    async fn catalog_version(&self) -> Result<Option<CatalogVersion>, RepositoryError>;

    async fn catalog_published_at(&self) -> Result<Option<DateTime<Utc>>, RepositoryError>;

    /// `/readyz`：数据库与最近发布状态检查。
    async fn ready(&self) -> Result<bool, RepositoryError>;

    // ---- submissions ----

    async fn create_submission(&self, s: &Submission) -> Result<(), RepositoryError>;

    async fn get_submission(
        &self,
        id: &SubmissionId,
    ) -> Result<Option<Submission>, RepositoryError>;

    async fn list_submissions(
        &self,
        status: Option<SubmissionStatus>,
    ) -> Result<Vec<Submission>, RepositoryError>;

    async fn update_submission(&self, s: &Submission) -> Result<(), RepositoryError>;

    async fn find_submission_by_identity(
        &self,
        identity: &PluginIdentity,
    ) -> Result<Option<Submission>, RepositoryError>;

    async fn find_submission_by_idempotency(
        &self,
        actor_id: &str,
        key: &str,
    ) -> Result<Option<Submission>, RepositoryError>;

    // ---- audit / admin ----

    async fn append_audit(&self, e: &AuditEvent) -> Result<(), RepositoryError>;

    /// 隐藏/下架使用 soft state（§12.3：不做不可追溯的物理删除）。
    async fn set_item_status(
        &self,
        id: &CatalogItemId,
        status: CatalogItemStatus,
    ) -> Result<(), RepositoryError>;

    /// 投稿发布：把单条候选写入已发布目录（不经过整库重建）。
    async fn upsert_published_item(&self, item: &CatalogItem) -> Result<(), RepositoryError>;

    async fn record_sync_run(&self, run: &SyncRun) -> Result<(), RepositoryError>;

    /// 更新已记录的同步任务（状态/冲突/错误摘要，N3 复核修复）。
    async fn update_sync_run(&self, run: &SyncRun) -> Result<(), RepositoryError>;

    async fn sync_runs(&self, limit: usize) -> Result<Vec<SyncRun>, RepositoryError>;
}

/// opaque cursor 编解码（§8.1）：base64 URL-safe 的 `{"offset": N}`。
/// 存储层共享实现，in-memory 与 postgres 一致。
pub fn encode_cursor(offset: usize) -> Result<String, RepositoryError> {
    use base64::Engine;
    let payload = serde_json::json!({ "offset": offset }).to_string();
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes()))
}

/// 游标 offset 上限（安全审查 M6：防止超大 OFFSET 扫描与 i64 溢出）。
pub const MAX_CURSOR_OFFSET: usize = 100_000;

pub fn decode_cursor(cursor: Option<&str>) -> Result<usize, RepositoryError> {
    use base64::Engine;
    let Some(cursor) = cursor else { return Ok(0) };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| RepositoryError::Invalid("malformed cursor".into()))?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| RepositoryError::Invalid("malformed cursor".into()))?;
    let offset = value
        .get("offset")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .ok_or_else(|| RepositoryError::Invalid("malformed cursor".into()))?;
    if offset > MAX_CURSOR_OFFSET {
        return Err(RepositoryError::Invalid(
            "cursor offset out of range".into(),
        ));
    }
    Ok(offset)
}
