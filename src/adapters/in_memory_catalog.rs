//! In-memory `CatalogRepository` fake（§10.2：与 PostgreSQL adapter 共用同一 interface）。
//! 用途：测试与无数据库的开发环境。

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::sync::Mutex;

use crate::application::repository::{
    decode_cursor, encode_cursor, CatalogRepository, SnapshotMeta, StoredSnapshot, SyncRun,
};
use crate::domain::catalog::{
    CatalogItem, CatalogItemId, CatalogItemStatus, CatalogPage, CatalogQuery, CatalogVersion,
    SourceId,
};
use crate::domain::category::{canonical_taxonomy, Category};
use crate::domain::identity::PluginIdentity;
use crate::domain::source::{PublicSourceError, SourceDescriptor};
use crate::domain::submission::{AuditEvent, Submission, SubmissionId, SubmissionStatus};
use crate::error::RepositoryError;

#[derive(Debug, Default)]
struct State {
    sources: Vec<SourceDescriptor>,
    /// last-known-good 快照（按 source）。
    snapshots: HashMap<String, StoredSnapshot>,
    /// 已发布目录。
    published: Vec<CatalogItem>,
    categories: Vec<Category>,
    submissions: Vec<Submission>,
    audit: Vec<AuditEvent>,
    sync_runs: Vec<SyncRun>,
    catalog_version: Option<CatalogVersion>,
    published_at: Option<DateTime<Utc>>,
    publish_seq: u64,
}

#[derive(Debug, Clone, Default)]
pub struct InMemoryCatalog {
    state: Arc<Mutex<State>>,
}

impl InMemoryCatalog {
    pub fn new() -> Self {
        InMemoryCatalog {
            state: Arc::new(Mutex::new(State {
                categories: canonical_taxonomy(),
                ..Default::default()
            })),
        }
    }
}

impl InMemoryCatalog {
    /// 稳定排序：与聚合器的 sort_key 一致（§7.3）。
    fn stable_sort(items: &mut [CatalogItem]) {
        items.sort_by(|a, b| {
            let ak = crate::application::aggregation_service::sort_key(
                &a.name,
                a.identity.identity_key(),
            );
            let bk = crate::application::aggregation_service::sort_key(
                &b.name,
                b.identity.identity_key(),
            );
            ak.cmp(&bk)
        });
    }
}

#[async_trait::async_trait]
impl CatalogRepository for InMemoryCatalog {
    async fn ensure_sources(&self, sources: &[SourceDescriptor]) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        state.sources = sources.to_vec();
        Ok(())
    }

    async fn begin_snapshot(
        &self,
        source: &SourceId,
        meta: &SnapshotMeta,
        items: Vec<CatalogItem>,
    ) -> Result<String, RepositoryError> {
        let mut state = self.state.lock().await;
        let id = format!("snp_{}", uuid::Uuid::new_v4().simple());
        state.snapshots.insert(
            source.as_str().to_string(),
            StoredSnapshot {
                source_id: source.clone(),
                meta: meta.clone(),
                items,
            },
        );
        Ok(id)
    }

    async fn publish(&self, items: &[CatalogItem]) -> Result<CatalogVersion, RepositoryError> {
        let mut state = self.state.lock().await;
        state.publish_seq += 1;
        let version = CatalogVersion::new(format!(
            "cat_{}_{:04}",
            Utc::now().format("%Y%m%d_%H%M%S"),
            state.publish_seq
        ));
        let now = Utc::now();

        // §12.3 / §7.2：重建目录时保留人工状态（hidden/rejected）与
        // 投稿发布项（provenance 标记 submission:），不做不可追溯的物理删除。
        let mut preserved: Vec<CatalogItem> = vec![];
        for existing in &state.published {
            let in_new = items
                .iter()
                .any(|i| i.identity.identity_key() == existing.identity.identity_key());
            let submission_sourced = existing
                .provenance
                .iter()
                .any(|p| p.revision.starts_with("submission:"));
            let manually_managed = matches!(
                existing.status,
                CatalogItemStatus::Hidden | CatalogItemStatus::Rejected
            );
            if !in_new && (submission_sourced || manually_managed) {
                let mut kept = existing.clone();
                kept.catalog_version = version.clone();
                preserved.push(kept);
            }
        }

        let mut published: Vec<CatalogItem> = items.to_vec();
        for item in &mut published {
            // 人工状态优先：曾在目录中且为 hidden/rejected 的条目保持原状态。
            if let Some(existing) = state
                .published
                .iter()
                .find(|e| e.identity.identity_key() == item.identity.identity_key())
            {
                item.status = match existing.status {
                    CatalogItemStatus::Hidden => CatalogItemStatus::Hidden,
                    CatalogItemStatus::Rejected => CatalogItemStatus::Rejected,
                    _ => CatalogItemStatus::Published,
                };
            } else {
                item.status = CatalogItemStatus::Published;
            }
            item.catalog_version = version.clone();
            item.indexed_at = now;
        }
        published.extend(preserved);
        Self::stable_sort(&mut published);
        state.published = published;
        state.catalog_version = Some(version.clone());
        state.published_at = Some(now);
        Ok(version)
    }

    async fn current_snapshots(&self) -> Result<Vec<StoredSnapshot>, RepositoryError> {
        let state = self.state.lock().await;
        let mut out: Vec<_> = state.snapshots.values().cloned().collect();
        out.sort_by(|a, b| a.source_id.as_str().cmp(b.source_id.as_str()));
        Ok(out)
    }

    async fn list_published(&self, query: &CatalogQuery) -> Result<CatalogPage, RepositoryError> {
        let state = self.state.lock().await;
        let q = query.q.as_deref().map(|s| s.to_lowercase());
        let mut items: Vec<CatalogItem> = state
            .published
            .iter()
            .filter(|item| item.status == CatalogItemStatus::Published)
            .filter(|item| {
                query.categories.is_empty()
                    || item
                        .categories
                        .iter()
                        .any(|c| query.categories.iter().any(|qc| qc == c))
            })
            .filter(|item| {
                query.sources.is_empty()
                    || item
                        .source_ids
                        .iter()
                        .any(|s| query.sources.iter().any(|qs| qs == s.as_str()))
            })
            .filter(|item| match &q {
                None => true,
                Some(q) => {
                    item.name.to_lowercase().contains(q)
                        || item.description.to_lowercase().contains(q)
                        || item.author.name.to_lowercase().contains(q)
                }
            })
            .cloned()
            .collect();

        // 排序（§7.3：稳定排序，identity_key 作最终 tie-breaker）。
        match query.sort {
            crate::domain::catalog::SortOrder::Updated => items.sort_by(|a, b| {
                let ak = a.repository_updated_at.unwrap_or(DateTime::<Utc>::MIN_UTC);
                let bk = b.repository_updated_at.unwrap_or(DateTime::<Utc>::MIN_UTC);
                bk.cmp(&ak)
                    .then_with(|| sort_key_pair(a).cmp(&sort_key_pair(b)))
            }),
            _ => Self::stable_sort(&mut items),
        }

        // opaque cursor：base64({"offset": N})（§8.1）。
        let offset = decode_cursor(query.cursor.as_deref())?;
        if offset > items.len() {
            return Ok(CatalogPage {
                items: vec![],
                next_cursor: None,
            });
        }
        let end = (offset + query.limit).min(items.len());
        let page_items = items[offset..end].to_vec();
        let next_cursor = if end < items.len() {
            Some(encode_cursor(end)?)
        } else {
            None
        };
        Ok(CatalogPage {
            items: page_items,
            next_cursor,
        })
    }

    async fn get_published(
        &self,
        id: &CatalogItemId,
    ) -> Result<Option<CatalogItem>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state
            .published
            .iter()
            .find(|item| &item.id == id && item.status == CatalogItemStatus::Published)
            .cloned())
    }

    async fn find_identity(
        &self,
        identity: &PluginIdentity,
    ) -> Result<Option<CatalogItem>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state
            .published
            .iter()
            .find(|item| item.identity.identity_key() == identity.identity_key())
            .cloned())
    }

    async fn categories(&self) -> Result<Vec<Category>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state.categories.clone())
    }

    async fn sources(&self) -> Result<Vec<SourceDescriptor>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state.sources.clone())
    }

    async fn set_source_sync_result(
        &self,
        source_id: &SourceId,
        result: Result<SnapshotMeta, PublicSourceError>,
    ) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        let src = state
            .sources
            .iter_mut()
            .find(|s| &s.id == source_id)
            .ok_or_else(|| RepositoryError::NotFound(format!("source {source_id}")))?;
        match result {
            Ok(meta) => {
                src.last_successful_sync = Some(meta.fetched_at);
                src.last_error = None;
            }
            Err(e) => {
                src.last_error = Some(e);
            }
        }
        Ok(())
    }

    async fn catalog_version(&self) -> Result<Option<CatalogVersion>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state.catalog_version.clone())
    }

    async fn catalog_published_at(&self) -> Result<Option<DateTime<Utc>>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state.published_at)
    }

    async fn ready(&self) -> Result<bool, RepositoryError> {
        Ok(true)
    }

    async fn create_submission(&self, s: &Submission) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        if state.submissions.iter().any(|x| x.id == s.id) {
            return Err(RepositoryError::Conflict(format!(
                "submission {} exists",
                s.id
            )));
        }
        // 原子兜底（安全审查 M5）：幂等键与 open identity 在单锁内检查+插入，
        // 消除 service 层检查与写入之间的 TOCTOU 窗口。
        if let Some(key) = s.idempotency_key.as_deref() {
            if state
                .submissions
                .iter()
                .any(|x| x.actor_id == s.actor_id && x.idempotency_key.as_deref() == Some(key))
            {
                return Err(RepositoryError::Conflict(
                    "idempotency key already used".into(),
                ));
            }
        }
        if let Some(identity) = &s.identity {
            let open = state.submissions.iter().any(|x| {
                x.identity.as_ref().is_some_and(|i| {
                    i.identity_key() == identity.identity_key()
                        && matches!(
                            x.status,
                            SubmissionStatus::Received
                                | SubmissionStatus::Validated
                                | SubmissionStatus::AwaitingReview
                                | SubmissionStatus::Accepted
                        )
                })
            });
            if open {
                return Err(RepositoryError::Conflict(
                    "open submission for identity exists".into(),
                ));
            }
        }
        state.submissions.push(s.clone());
        Ok(())
    }

    async fn get_submission(
        &self,
        id: &SubmissionId,
    ) -> Result<Option<Submission>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state.submissions.iter().find(|s| s.id == *id).cloned())
    }

    async fn list_submissions(
        &self,
        status: Option<SubmissionStatus>,
    ) -> Result<Vec<Submission>, RepositoryError> {
        let state = self.state.lock().await;
        let mut out: Vec<Submission> = state
            .submissions
            .iter()
            .filter(|s| status.is_none_or(|st| s.status == st))
            .cloned()
            .collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        Ok(out)
    }

    async fn update_submission(&self, s: &Submission) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        let idx = state
            .submissions
            .iter()
            .position(|x| x.id == s.id)
            .ok_or_else(|| RepositoryError::NotFound(format!("submission {}", s.id)))?;
        state.submissions[idx] = s.clone();
        Ok(())
    }

    async fn find_submission_by_identity(
        &self,
        identity: &PluginIdentity,
    ) -> Result<Option<Submission>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state
            .submissions
            .iter()
            .find(|s| {
                s.identity
                    .as_ref()
                    .is_some_and(|i| i.identity_key() == identity.identity_key())
            })
            .cloned())
    }

    async fn find_submission_by_idempotency(
        &self,
        actor_id: &str,
        key: &str,
    ) -> Result<Option<Submission>, RepositoryError> {
        let state = self.state.lock().await;
        Ok(state
            .submissions
            .iter()
            .find(|s| s.actor_id == actor_id && s.idempotency_key.as_deref() == Some(key))
            .cloned())
    }

    async fn append_audit(&self, e: &AuditEvent) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        state.audit.push(e.clone());
        Ok(())
    }

    async fn set_item_status(
        &self,
        id: &CatalogItemId,
        status: CatalogItemStatus,
    ) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        let item = state
            .published
            .iter_mut()
            .find(|i| &i.id == id)
            .ok_or_else(|| RepositoryError::NotFound(format!("item {id}")))?;
        item.status = status;
        Self::bump_version(&mut state);
        Ok(())
    }

    async fn upsert_published_item(&self, item: &CatalogItem) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        // N2 复核修复：投稿发布不得复活人工下架/拒绝项（S1 语义补全）。
        if let Some(existing) = state
            .published
            .iter()
            .find(|i| i.identity.identity_key() == item.identity.identity_key())
        {
            if matches!(
                existing.status,
                CatalogItemStatus::Hidden | CatalogItemStatus::Rejected
            ) {
                return Err(RepositoryError::Conflict(
                    "item is hidden or rejected; cannot republish".into(),
                ));
            }
        }
        let mut item = item.clone();
        item.status = CatalogItemStatus::Published;
        item.indexed_at = Utc::now();
        if let Some(existing) = state
            .published
            .iter_mut()
            .find(|i| i.identity.identity_key() == item.identity.identity_key())
        {
            *existing = item;
        } else {
            state.published.push(item);
        }
        Self::stable_sort(&mut state.published);
        Self::bump_version(&mut state);
        Ok(())
    }

    async fn record_sync_run(&self, run: &SyncRun) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        state.sync_runs.push(run.clone());
        Ok(())
    }

    async fn update_sync_run(&self, run: &SyncRun) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().await;
        let idx = state
            .sync_runs
            .iter()
            .position(|r| r.id == run.id)
            .ok_or_else(|| RepositoryError::NotFound(format!("sync run {}", run.id)))?;
        state.sync_runs[idx] = run.clone();
        Ok(())
    }

    async fn sync_runs(&self, limit: usize) -> Result<Vec<SyncRun>, RepositoryError> {
        let state = self.state.lock().await;
        let mut runs: Vec<_> = state.sync_runs.iter().rev().take(limit).cloned().collect();
        runs.reverse();
        Ok(runs)
    }
}

impl InMemoryCatalog {
    fn bump_version(state: &mut State) {
        state.publish_seq += 1;
        let version = CatalogVersion::new(format!(
            "cat_{}_{:04}",
            Utc::now().format("%Y%m%d_%H%M%S"),
            state.publish_seq
        ));
        for item in &mut state.published {
            item.catalog_version = version.clone();
        }
        state.catalog_version = Some(version);
        state.published_at = Some(Utc::now());
    }
}

fn sort_key_pair(item: &CatalogItem) -> (String, String) {
    crate::application::aggregation_service::sort_key(&item.name, item.identity.identity_key())
}
