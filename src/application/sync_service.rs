//! 同步编排（§4.1 / §4.2 / §13）：拉取 → 校验 → 去重 → 跨 source 合并 →
//! 原子发布；单 source 失败保留 last-known-good，不清空市场。

use std::sync::Arc;
use std::time::Instant;

use tracing::{info, warn};

use crate::application::aggregation_service::{
    dedupe_within_snapshot, merge_across_sources, normalize_entry, MergeInput,
};
use crate::application::repository::{CatalogRepository, SnapshotMeta, StoredSnapshot, SyncRun};
use crate::application::time::Clock;
use crate::domain::catalog::{CatalogItem, CatalogItemStatus, CatalogVersion, SourceId};
use crate::domain::source::{FetchRequest, PublicSourceError, SourceReader};
use crate::error::{CatalogError, RepositoryError};
use crate::observability::Metrics;

/// 单 source 同步结果。
#[derive(Debug, Clone)]
pub struct SourceSyncResult {
    pub source_id: SourceId,
    pub ok: bool,
    pub fetched: bool,
    pub revision: Option<String>,
    pub error: Option<PublicSourceError>,
    pub items_count: usize,
    pub duration_ms: u64,
}

/// 一次同步的汇总报告。
#[derive(Debug, Clone)]
pub struct SyncReport {
    pub catalog_version: Option<CatalogVersion>,
    pub per_source: Vec<SourceSyncResult>,
}

/// 失败比例阈值：超过则整份 snapshot 不发布（§13）。
pub const FAILURE_RATIO_THRESHOLD: f64 = 0.5;

pub struct SyncService {
    repo: Arc<dyn CatalogRepository>,
    clock: Arc<dyn Clock>,
    metrics: Arc<Metrics>,
}

impl SyncService {
    pub fn new(
        repo: Arc<dyn CatalogRepository>,
        clock: Arc<dyn Clock>,
        metrics: Arc<Metrics>,
    ) -> Self {
        SyncService {
            repo,
            clock,
            metrics,
        }
    }

    /// 执行一次同步。`only_source` 为 None 时同步全部启用的 source。
    pub async fn run_sync(
        &self,
        readers: &[Box<dyn SourceReader>],
        only_source: Option<&SourceId>,
    ) -> Result<SyncReport, CatalogError> {
        let mut per_source = Vec::new();
        let mut pending_runs: Vec<SyncRun> = Vec::new();

        // 上次成功快照的 meta（提供 ETag / Last-Modified 条件请求，§6.2）。
        let by_source: std::collections::HashMap<String, StoredSnapshot> = self
            .repo
            .current_snapshots()
            .await
            .map_err(er)?
            .into_iter()
            .map(|s| (s.source_id.as_str().to_string(), s))
            .collect();

        for reader in readers {
            let desc = reader.descriptor().clone();
            if let Some(only) = only_source {
                if &desc.id != only {
                    continue;
                }
            }
            if !desc.enabled {
                continue;
            }

            let started = Instant::now();
            let sync_started_at = self.clock.now();
            self.metrics.source_sync_started(desc.id.as_str());
            let prev = by_source.get(desc.id.as_str());

            let fetch_req = FetchRequest {
                revision_hint: prev.map(|p| p.meta.revision.clone()),
                etag: prev.and_then(|p| p.meta.etag.clone()),
                last_modified: prev.and_then(|p| p.meta.last_modified.clone()),
            };

            // 每个 source 产生一个结果；公共尾部记录 sync_run + 汇总。
            let source_result: SourceSyncResult = match reader.fetch_snapshot(&fetch_req).await {
                Ok(snapshot) if snapshot.unchanged => {
                    info!(source_id = %desc.id, "snapshot unchanged, keeping last-known-good");
                    let items_count = prev.map(|p| p.items.len()).unwrap_or(0);
                    SourceSyncResult {
                        source_id: desc.id.clone(),
                        ok: true,
                        fetched: false,
                        revision: Some(snapshot.revision),
                        error: None,
                        items_count,
                        duration_ms: started.elapsed().as_millis() as u64,
                    }
                }
                Ok(snapshot) => {
                    // 归一化 + source 内去重（§7.1）。
                    let mut candidates = Vec::new();
                    let mut diagnostics = Vec::new();
                    let total = snapshot.items.len();
                    // §13：失败比例只统计归一化硬拒绝的条数；
                    // 去重合并的重复条目是合法输入（§7.1），不计入失败。
                    for raw in snapshot.items {
                        let out = normalize_entry(&raw);
                        diagnostics.extend(out.diagnostics);
                        if let Some(item) = out.item {
                            candidates.push(item);
                        }
                    }
                    let hard_rejected = total.saturating_sub(candidates.len());
                    let (deduped, dup_diags) = dedupe_within_snapshot(candidates);
                    diagnostics.extend(dup_diags);

                    // 失败比例阈值（§13）。
                    let rejected = hard_rejected;
                    let ratio = if total > 0 {
                        rejected as f64 / total as f64
                    } else {
                        0.0
                    };
                    if ratio > FAILURE_RATIO_THRESHOLD {
                        let msg = format!(
                            "snapshot rejected: {rejected}/{total} entries failed validation"
                        );
                        warn!(source_id = %desc.id, "{msg}");
                        self.metrics.source_sync_failed(desc.id.as_str());
                        let public = PublicSourceError {
                            code: "validation_failed_ratio".into(),
                            message: msg,
                        };
                        self.repo
                            .set_source_sync_result(&desc.id, Err(public.clone()))
                            .await
                            .map_err(er)?;
                        SourceSyncResult {
                            source_id: desc.id.clone(),
                            ok: false,
                            fetched: true,
                            revision: Some(snapshot.revision),
                            error: Some(public),
                            items_count: deduped.len(),
                            duration_ms: started.elapsed().as_millis() as u64,
                        }
                    } else {
                        // 写入 last-known-good 快照（§4.2）。
                        let meta = SnapshotMeta {
                            revision: snapshot.revision.clone(),
                            content_digest: snapshot.content_digest.clone(),
                            etag: snapshot.etag.clone(),
                            last_modified: snapshot.last_modified.clone(),
                            fetched_at: snapshot.fetched_at,
                            diagnostics,
                        };
                        let items: Vec<CatalogItem> = deduped
                            .iter()
                            .map(|e| {
                                let mut item = CatalogItem::from_identity(e.identity.clone());
                                item.name = e.name.clone();
                                item.description = e.description.clone();
                                item.author = crate::domain::catalog::Author {
                                    name: e.author.clone(),
                                };
                                item.categories = e.categories.clone();
                                item.version = e.version.clone();
                                item.raw_version = e.raw_version.clone();
                                item.install = e.install.clone();
                                item.license = e.license.clone();
                                item.repository_updated_at = e.repository_updated_at;
                                item.source_ids = vec![desc.id.clone()];
                                item.status = CatalogItemStatus::Pending;
                                item
                            })
                            .collect();
                        self.repo
                            .begin_snapshot(&desc.id, &meta, items.clone())
                            .await
                            .map_err(er)?;
                        self.repo
                            .set_source_sync_result(&desc.id, Ok(meta))
                            .await
                            .map_err(er)?;
                        SourceSyncResult {
                            source_id: desc.id.clone(),
                            ok: true,
                            fetched: true,
                            revision: Some(snapshot.revision),
                            error: None,
                            items_count: items.len(),
                            duration_ms: started.elapsed().as_millis() as u64,
                        }
                    }
                }
                Err(e) => {
                    warn!(source_id = %desc.id, error = %e, "source sync failed; keeping last-known-good");
                    self.metrics.source_sync_failed(desc.id.as_str());
                    let public = public_error(&e);
                    self.repo
                        .set_source_sync_result(&desc.id, Err(public.clone()))
                        .await
                        .map_err(er)?;
                    SourceSyncResult {
                        source_id: desc.id.clone(),
                        ok: false,
                        fetched: true,
                        revision: None,
                        error: Some(public),
                        items_count: prev.map(|p| p.items.len()).unwrap_or(0),
                        duration_ms: started.elapsed().as_millis() as u64,
                    }
                }
            };

            // 公共尾部：立即落库（N3 复核修复：不在合并后批量落库，避免
            // 中途 repo 错误时丢失记录）；冲突/发布失败在合并后 UPDATE。
            let run = SyncRun {
                id: format!("run_{}", uuid::Uuid::new_v4().simple()),
                source_id: source_result.source_id.clone(),
                started_at: sync_started_at,
                finished_at: Some(self.clock.now()),
                status: if source_result.ok {
                    "success".into()
                } else {
                    "failed".into()
                },
                error_summary: source_result
                    .error
                    .as_ref()
                    .map(|e| format!("{}: {}", e.code, e.message)),
                items_count: source_result.items_count,
                conflicts: vec![],
            };
            self.repo.record_sync_run(&run).await.map_err(er)?;
            pending_runs.push(run);
            per_source.push(source_result);
        }

        // 跨 source 合并 + 原子发布（§7.2 / §11）。
        let snapshots = self.repo.current_snapshots().await.map_err(er)?;
        let sources = self.repo.sources().await.map_err(er)?;
        let priority: std::collections::HashMap<String, i32> = sources
            .iter()
            .map(|s| (s.id.as_str().to_string(), s.priority))
            .collect();
        // §13 / 审查 L5：禁用 source 不参与合并——其条目在下次成功发布时
        // 随投影重建移除（不立即清除；同步失败不清空目录）。
        let enabled: std::collections::HashSet<String> = sources
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.id.as_str().to_string())
            .collect();

        let mut inputs: Vec<MergeInput> = Vec::new();
        for snap in &snapshots {
            if !enabled.contains(snap.source_id.as_str()) {
                continue;
            }
            let items = snap
                .items
                .iter()
                .map(|item| {
                    use crate::application::aggregation_service::NormalizedEntry;
                    use crate::domain::identity::PluginIdentity;
                    let identity = PluginIdentity::from_github(
                        item.identity.owner_key(),
                        item.identity.project_key(),
                        item.repository_url.clone(),
                    );
                    NormalizedEntry {
                        identity,
                        name: item.name.clone(),
                        description: item.description.clone(),
                        author: item.author.name.clone(),
                        categories: item.categories.clone(),
                        version: item.version.clone(),
                        raw_version: item.raw_version.clone(),
                        repository_url: item.repository_url.clone(),
                        license: item.license.clone(),
                        repository_updated_at: item.repository_updated_at,
                        install: item.install.clone(),
                    }
                })
                .collect::<Vec<_>>();
            inputs.push(MergeInput {
                source_id: snap.source_id.clone(),
                priority: priority.get(snap.source_id.as_str()).copied().unwrap_or(0),
                revision: snap.meta.revision.clone(),
                synced_at: snap.meta.fetched_at,
                items,
            });
        }

        let now = self.clock.now();

        // §4.2：没有任何成功快照时不清空市场（保留上次发布），也不产生新版本。
        if inputs.is_empty() {
            warn!("no successful source snapshots; catalog left unchanged");
            let version = self.repo.catalog_version().await.map_err(er)?;
            return Ok(SyncReport {
                catalog_version: version,
                per_source,
            });
        }

        let version = CatalogVersion::new("pending");
        let (merged, conflicts) = merge_across_sources(&inputs, now, &version);
        for c in &conflicts {
            warn!(identity = %c.identity_key, field = %c.field, "{}", c.message);
        }

        // 冲突写入首个 sync_run（§7.2 第 7 条：供维护者处理；N3 复核：
        // 不再向每个 per-source run 全量克隆）。
        if let (Some(first), false) = (pending_runs.first_mut(), conflicts.is_empty()) {
            first.conflicts = conflicts;
            self.repo.update_sync_run(first).await.map_err(er)?;
        }

        let publish_result = self.repo.publish(&merged).await;
        match publish_result {
            Ok(version) => {
                self.metrics
                    .catalog_published(merged.len(), now.timestamp());
                info!(catalog_version = %version, items = merged.len(), "catalog published");
                Ok(SyncReport {
                    catalog_version: Some(version),
                    per_source,
                })
            }
            Err(e) => {
                // N3 复核：发布失败时把已记录的 run 标记 failed。
                for run in &mut pending_runs {
                    run.status = "failed".into();
                    run.error_summary = Some(format!("publish failed: {e}"));
                    let _ = self.repo.update_sync_run(run).await;
                }
                Err(er(e))
            }
        }
    }
}

fn er(e: RepositoryError) -> CatalogError {
    CatalogError::Internal(e.to_string())
}

/// 把 source 错误转成公开（脱敏）错误（§12.1：不返回 secret 或完整 body）。
fn public_error(e: &crate::error::SourceReadError) -> PublicSourceError {
    use crate::error::SourceReadError;
    let (code, message) = match e {
        SourceReadError::Network(_) => ("network", "source unreachable"),
        SourceReadError::Http { status, .. } => {
            ("http_error", &format!("source returned HTTP {status}")[..])
        }
        SourceReadError::Timeout => ("timeout", "source request timed out"),
        SourceReadError::TooLarge => (
            "response_too_large",
            "source response exceeds the configured limit",
        ),
        SourceReadError::Schema(m) => ("schema_error", m.as_str()),
        SourceReadError::Decode(_) => ("decode_error", "source returned invalid JSON"),
        SourceReadError::Redirect => ("redirect_limit", "source redirect limit exceeded"),
        SourceReadError::InvalidHost(h) => {
            return PublicSourceError {
                code: "invalid_host".into(),
                message: format!("endpoint host not allowed: {h}"),
            }
        }
    };
    PublicSourceError {
        code: code.into(),
        message: message.into(),
    }
}
