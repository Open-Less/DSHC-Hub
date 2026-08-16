//! PostgreSQL `CatalogRepository`（D6 冻结，feature "postgres"）。
//! 发布操作必须是事务性的（§11）：先写快照/重建投影，再在同一事务中
//! 推进 catalog version；读取始终只读已发布版本。

use chrono::{DateTime, Utc};
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Json;
use sqlx::{PgPool, Row, Transaction};

use crate::application::repository::{
    decode_cursor, encode_cursor, CatalogRepository, SnapshotMeta, StoredSnapshot, SyncRun,
};
use crate::domain::catalog::InstallHint;
use crate::domain::catalog::{
    CatalogItem, CatalogItemId, CatalogItemStatus, CatalogPage, CatalogQuery, CatalogVersion,
    SourceId,
};
use crate::domain::category::Category;
use crate::domain::identity::PluginIdentity;
use crate::domain::source::{PublicSourceError, SourceDescriptor};
use crate::domain::submission::{
    AuditEvent, Diagnostic, GithubMeta, Submission, SubmissionId, SubmissionStatus,
};
use crate::error::RepositoryError;

#[derive(Debug, Clone)]
pub struct PostgresCatalog {
    pool: PgPool,
}

impl PostgresCatalog {
    /// 连接并执行 migrations（§14.5：migration 可从空库执行）。
    pub async fn connect(database_url: &str) -> Result<Self, RepositoryError> {
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(database_url)
            .await
            .map_err(|e| RepositoryError::Internal(format!("cannot connect to postgres: {e}")))?;
        sqlx::migrate!()
            .run(&pool)
            .await
            .map_err(|e| RepositoryError::Internal(format!("migration failed: {e}")))?;
        Ok(PostgresCatalog { pool })
    }

    fn internal(e: sqlx::Error) -> RepositoryError {
        match e {
            sqlx::Error::RowNotFound => RepositoryError::NotFound("row not found".into()),
            other => RepositoryError::Internal(format!("postgres error: {other}")),
        }
    }

    /// 事务内推进 catalog version 并返回新版本。
    async fn bump_version_tx(
        tx: &mut Transaction<'_, sqlx::Postgres>,
    ) -> Result<CatalogVersion, RepositoryError> {
        let row = sqlx::query(
            "UPDATE catalog_meta SET version_seq = version_seq + 1 WHERE id = 1 RETURNING version_seq",
        )
        .fetch_one(&mut **tx)
        .await
        .map_err(Self::internal)?;
        let seq: i64 = row.get("version_seq");
        let now = Utc::now();
        let version =
            CatalogVersion::new(format!("cat_{}_{:04}", now.format("%Y%m%d_%H%M%S"), seq));
        sqlx::query("UPDATE catalog_meta SET version = $1, published_at = $2 WHERE id = 1")
            .bind(version.as_str())
            .bind(now)
            .execute(&mut **tx)
            .await
            .map_err(Self::internal)?;
        Ok(version)
    }

    /// 把目录项写入当前事务（重建投影用）。
    async fn insert_item_tx(
        tx: &mut Transaction<'_, sqlx::Postgres>,
        item: &CatalogItem,
        version: &CatalogVersion,
        now: DateTime<Utc>,
    ) -> Result<(), RepositoryError> {
        let identity = &item.identity;
        sqlx::query(
            "INSERT INTO plugin_identities (identity_digest, owner_key, project_key, repository_url)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (identity_digest) DO NOTHING",
        )
        .bind(identity.identity_key())
        .bind(identity.owner_key())
        .bind(identity.project_key())
        .bind(identity.repository_url().as_str())
        .execute(&mut **tx)
        .await
        .map_err(Self::internal)?;

        sqlx::query(
            "INSERT INTO catalog_items
             (id, identity_digest, name, description, author_name, version, raw_version,
              repository_url, source_ids_jsonb, provenance_jsonb, install_jsonb, license,
              default_branch, repository_updated_at, indexed_at, catalog_version, status)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
             ON CONFLICT (id) DO UPDATE SET
               name = EXCLUDED.name, description = EXCLUDED.description,
               author_name = EXCLUDED.author_name, version = EXCLUDED.version,
               raw_version = EXCLUDED.raw_version, source_ids_jsonb = EXCLUDED.source_ids_jsonb,
               provenance_jsonb = EXCLUDED.provenance_jsonb, install_jsonb = EXCLUDED.install_jsonb,
               license = EXCLUDED.license, default_branch = EXCLUDED.default_branch,
               repository_updated_at = EXCLUDED.repository_updated_at,
               indexed_at = EXCLUDED.indexed_at, catalog_version = EXCLUDED.catalog_version,
               status = EXCLUDED.status",
        )
        .bind(item.id.as_str())
        .bind(identity.identity_key())
        .bind(&item.name)
        .bind(&item.description)
        .bind(&item.author.name)
        .bind(&item.version)
        .bind(&item.raw_version)
        .bind(identity.repository_url().as_str())
        .bind(Json(&item.source_ids))
        .bind(Json(&item.provenance))
        .bind(Json(&item.install))
        .bind(&item.license)
        .bind(&item.default_branch)
        .bind(item.repository_updated_at)
        .bind(now)
        .bind(version.as_str())
        .bind(status_str(item.status))
        .execute(&mut **tx)
        .await
        .map_err(Self::internal)?;

        sqlx::query("DELETE FROM plugin_categories WHERE plugin_id = $1")
            .bind(item.id.as_str())
            .execute(&mut **tx)
            .await
            .map_err(Self::internal)?;
        for cat in &item.categories {
            sqlx::query(
                "INSERT INTO plugin_categories (plugin_id, category_id) VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
            )
            .bind(item.id.as_str())
            .bind(cat)
            .execute(&mut **tx)
            .await
            .map_err(Self::internal)?;
        }
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct SnapshotRow {
    #[allow(dead_code)] // 保留用于审计/调试（§11 source_snapshots.id/status）
    id: String,
    source_id: String,
    revision: String,
    content_digest: String,
    #[allow(dead_code)]
    status: String,
    items_jsonb: Json<Vec<CatalogItem>>,
    etag: Option<String>,
    last_modified: Option<String>,
    diagnostics_jsonb: Json<Vec<Diagnostic>>,
    fetched_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct SourceRow {
    id: String,
    display_name: String,
    kind: String,
    endpoint: String,
    priority: i32,
    enabled: bool,
    last_successful_sync: Option<DateTime<Utc>>,
    last_error_jsonb: Option<Json<PublicSourceError>>,
}

#[derive(sqlx::FromRow)]
struct CategoryRow {
    id: String,
    name_zh: String,
    name_en: String,
    sort_order: i32,
    enabled: bool,
}

#[derive(sqlx::FromRow)]
struct CatalogItemRow {
    id: String,
    #[allow(dead_code)] // identity_digest 仅作索引（§5.2）
    identity_digest: String,
    name: String,
    description: String,
    author_name: String,
    version: Option<String>,
    raw_version: Option<String>,
    repository_url: String,
    source_ids_jsonb: Json<Vec<SourceId>>,
    provenance_jsonb: Json<Vec<crate::domain::catalog::ProvenanceEntry>>,
    install_jsonb: Json<InstallHint>,
    license: Option<String>,
    default_branch: Option<String>,
    repository_updated_at: Option<DateTime<Utc>>,
    indexed_at: DateTime<Utc>,
    catalog_version: String,
    status: String,
}

#[derive(sqlx::FromRow)]
struct SubmissionRow {
    id: String,
    actor_id: String,
    repository_url: String,
    #[allow(dead_code)] // identity_digest 仅作索引（§5.2）
    identity_digest: Option<String>,
    identity_jsonb: Option<Json<PluginIdentity>>,
    name: Option<String>,
    description: Option<String>,
    categories_jsonb: Json<Vec<String>>,
    target_source_id: String,
    status: String,
    github_meta_jsonb: Option<Json<GithubMeta>>,
    install_hint_jsonb: Option<Json<InstallHint>>,
    diagnostics_jsonb: Json<Vec<Diagnostic>>,
    idempotency_key: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// 从存储的 repository_url 重建 identity（owner/project 来自 URL，与
/// 归一化逻辑一致；catalog 中保存的 URL 已规范化，不会失败）。
fn identity_from_url(repository_url: &str) -> Result<PluginIdentity, RepositoryError> {
    let url = crate::domain::identity::CanonicalGithubUrl::parse(repository_url)
        .map_err(|e| RepositoryError::Internal(format!("stored url invalid: {e}")))?;
    let owner = url.owner().to_string();
    let repo = url.repo().to_string();
    Ok(PluginIdentity::from_github(&owner, &repo, url))
}

fn status_from_str(s: &str) -> Result<CatalogItemStatus, RepositoryError> {
    match s {
        "published" => Ok(CatalogItemStatus::Published),
        "hidden" => Ok(CatalogItemStatus::Hidden),
        "rejected" => Ok(CatalogItemStatus::Rejected),
        "pending" => Ok(CatalogItemStatus::Pending),
        other => Err(RepositoryError::Internal(format!("unknown status {other}"))),
    }
}

fn submission_status_from_str(s: &str) -> Result<SubmissionStatus, RepositoryError> {
    match s {
        "received" => Ok(SubmissionStatus::Received),
        "validated" => Ok(SubmissionStatus::Validated),
        "awaiting_review" => Ok(SubmissionStatus::AwaitingReview),
        "accepted" => Ok(SubmissionStatus::Accepted),
        "published" => Ok(SubmissionStatus::Published),
        "rejected" => Ok(SubmissionStatus::Rejected),
        "needs_changes" => Ok(SubmissionStatus::NeedsChanges),
        other => Err(RepositoryError::Internal(format!(
            "unknown submission status {other}"
        ))),
    }
}

#[async_trait::async_trait]
impl CatalogRepository for PostgresCatalog {
    async fn ensure_sources(&self, sources: &[SourceDescriptor]) -> Result<(), RepositoryError> {
        let mut tx = self.pool.begin().await.map_err(Self::internal)?;
        for s in sources {
            sqlx::query(
                "INSERT INTO sources (id, display_name, kind, endpoint, priority, enabled)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (id) DO UPDATE SET
                   display_name = EXCLUDED.display_name, kind = EXCLUDED.kind,
                   endpoint = EXCLUDED.endpoint, priority = EXCLUDED.priority,
                   enabled = EXCLUDED.enabled",
            )
            .bind(s.id.as_str())
            .bind(&s.display_name)
            .bind(match s.kind {
                crate::domain::source::SourceKind::Official => "official",
                crate::domain::source::SourceKind::Community => "community",
            })
            .bind(s.endpoint.as_str())
            .bind(s.priority)
            .bind(s.enabled)
            .execute(&mut *tx)
            .await
            .map_err(Self::internal)?;
        }
        tx.commit().await.map_err(Self::internal)?;
        Ok(())
    }

    async fn begin_snapshot(
        &self,
        source: &SourceId,
        meta: &SnapshotMeta,
        items: Vec<CatalogItem>,
    ) -> Result<String, RepositoryError> {
        let id = format!("snp_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO source_snapshots
             (id, source_id, revision, content_digest, status, items_jsonb, etag, last_modified,
              diagnostics_jsonb, fetched_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(&id)
        .bind(source.as_str())
        .bind(&meta.revision)
        .bind(&meta.content_digest)
        // §7.1 L1：存在诊断（重复/冲突）时标记 partially_valid 供审计区分。
        .bind(if meta.diagnostics.is_empty() {
            "ok"
        } else {
            "partially_valid"
        })
        .bind(Json(&items))
        .bind(&meta.etag)
        .bind(&meta.last_modified)
        .bind(Json(&meta.diagnostics))
        .bind(meta.fetched_at)
        .execute(&self.pool)
        .await
        .map_err(Self::internal)?;
        Ok(id)
    }

    async fn publish(&self, items: &[CatalogItem]) -> Result<CatalogVersion, RepositoryError> {
        let mut tx = self.pool.begin().await.map_err(Self::internal)?;
        let version = Self::bump_version_tx(&mut tx).await?;
        let now = Utc::now();

        // 重建投影（§11 事务发布），但保留：
        // - 人工状态（hidden/rejected，§12.3 soft state，不做不可追溯的物理删除）；
        // - 投稿发布项（provenance 标记 submission:，不在任何 source 快照中）。
        let existing_rows =
            sqlx::query("SELECT id, identity_digest, status, provenance_jsonb FROM catalog_items")
                .fetch_all(&mut *tx)
                .await
                .map_err(Self::internal)?;

        let mut preserved_ids: Vec<String> = vec![];
        let mut status_override: std::collections::HashMap<String, &'static str> =
            std::collections::HashMap::new();
        for row in existing_rows {
            let digest: String = row.get("identity_digest");
            let status: String = row.get("status");
            let provenance: serde_json::Value = row.get("provenance_jsonb");
            let in_new = items.iter().any(|i| i.identity.identity_key() == digest);
            let submission_sourced = provenance
                .as_array()
                .map(|arr| {
                    arr.iter().any(|p| {
                        p.get("revision")
                            .and_then(|r| r.as_str())
                            .is_some_and(|rev| rev.starts_with("submission:"))
                    })
                })
                .unwrap_or(false);
            if in_new {
                if status == "hidden" || status == "rejected" {
                    status_override.insert(
                        digest.clone(),
                        if status == "hidden" {
                            "hidden"
                        } else {
                            "rejected"
                        },
                    );
                }
            } else if submission_sourced || status == "hidden" || status == "rejected" {
                preserved_ids.push(row.get::<String, _>("id"));
            }
        }

        // N1 复核修复：只删除将被重建/替换的分类行；保留项（投稿发布、
        // 人工状态）的 plugin_categories 必须保留，否则 unhide 后分类丢失。
        sqlx::query("DELETE FROM plugin_categories WHERE NOT (plugin_id = ANY($1))")
            .bind(&preserved_ids)
            .execute(&mut *tx)
            .await
            .map_err(Self::internal)?;
        sqlx::query("DELETE FROM catalog_items WHERE NOT (id = ANY($1))")
            .bind(&preserved_ids)
            .execute(&mut *tx)
            .await
            .map_err(Self::internal)?;

        for item in items {
            let mut item = item.clone();
            item.status = match status_override.get(item.identity.identity_key()).copied() {
                Some("hidden") => CatalogItemStatus::Hidden,
                Some("rejected") => CatalogItemStatus::Rejected,
                _ => CatalogItemStatus::Published,
            };
            item.catalog_version = version.clone();
            item.indexed_at = now;
            Self::insert_item_tx(&mut tx, &item, &version, now).await?;
        }
        // 保留项推进到新版本（缓存一致性）。
        sqlx::query("UPDATE catalog_items SET catalog_version = $1 WHERE id = ANY($2)")
            .bind(version.as_str())
            .bind(&preserved_ids)
            .execute(&mut *tx)
            .await
            .map_err(Self::internal)?;
        tx.commit().await.map_err(Self::internal)?;
        Ok(version)
    }

    async fn current_snapshots(&self) -> Result<Vec<StoredSnapshot>, RepositoryError> {
        let rows: Vec<SnapshotRow> = sqlx::query_as(
            "SELECT DISTINCT ON (source_id) id, source_id, revision, content_digest, status,
                    items_jsonb, etag, last_modified, diagnostics_jsonb, fetched_at
             FROM source_snapshots
             ORDER BY source_id, fetched_at DESC, id DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Self::internal)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(StoredSnapshot {
                source_id: SourceId::new(row.source_id),
                meta: SnapshotMeta {
                    revision: row.revision,
                    content_digest: row.content_digest,
                    etag: row.etag,
                    last_modified: row.last_modified,
                    fetched_at: row.fetched_at,
                    diagnostics: row.diagnostics_jsonb.0,
                },
                items: row.items_jsonb.0,
            });
        }
        Ok(out)
    }

    async fn list_published(&self, query: &CatalogQuery) -> Result<CatalogPage, RepositoryError> {
        use sqlx::QueryBuilder;

        let offset = decode_cursor(query.cursor.as_deref())?;
        let mut qb: QueryBuilder<sqlx::Postgres> = QueryBuilder::new(
            "SELECT id, identity_digest, name, description, author_name, version, raw_version,
                    repository_url, source_ids_jsonb, provenance_jsonb, install_jsonb, license,
                    default_branch, repository_updated_at, indexed_at, catalog_version, status
             FROM catalog_items WHERE status = 'published'",
        );
        if !query.categories.is_empty() {
            qb.push(" AND id IN (SELECT plugin_id FROM plugin_categories WHERE category_id IN (");
            {
                let mut sep = qb.separated(", ");
                for c in &query.categories {
                    sep.push_bind(c);
                }
            }
            qb.push("))");
        }
        if !query.sources.is_empty() {
            qb.push(" AND source_ids_jsonb ?| ARRAY[");
            {
                let mut sep = qb.separated(", ");
                for s in &query.sources {
                    sep.push_bind(s);
                }
            }
            qb.push("]");
        }
        if let Some(q) = &query.q {
            qb.push(" AND (LOWER(name) LIKE ")
                .push_bind(format!("%{}%", q.to_lowercase()))
                .push(" OR LOWER(description) LIKE ")
                .push_bind(format!("%{}%", q.to_lowercase()))
                .push(" OR LOWER(author_name) LIKE ")
                .push_bind(format!("%{}%", q.to_lowercase()))
                .push(")");
        }
        // 确定性排序（§7.3）：LOWER(name) 近似 normalized key，id 作 tie-breaker。
        match query.sort {
            crate::domain::catalog::SortOrder::Updated => {
                qb.push(" ORDER BY repository_updated_at DESC NULLS LAST, LOWER(name), id");
            }
            _ => {
                qb.push(" ORDER BY LOWER(name), id");
            }
        }
        qb.push(" LIMIT ").push_bind(query.limit as i64 + 1);
        qb.push(" OFFSET ").push_bind(offset as i64);

        let rows: Vec<CatalogItemRow> = qb
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(Self::internal)?;

        let mut items = Vec::new();
        for row in rows {
            let id = CatalogItemId::new_public(&row.id);
            let identity = identity_from_url(&row.repository_url)?;
            let repository_url = identity.repository_url().clone();
            items.push(CatalogItem {
                id,
                identity,
                name: row.name,
                description: row.description,
                author: crate::domain::catalog::Author {
                    name: row.author_name,
                },
                categories: fetch_categories(&self.pool, &row.id).await?,
                version: row.version,
                raw_version: row.raw_version,
                repository_url,
                source_ids: row.source_ids_jsonb.0,
                provenance: row.provenance_jsonb.0,
                install: row.install_jsonb.0,
                license: row.license,
                default_branch: row.default_branch,
                repository_updated_at: row.repository_updated_at,
                indexed_at: row.indexed_at,
                catalog_version: CatalogVersion::new(row.catalog_version),
                status: status_from_str(&row.status)?,
            });
        }
        let has_more = items.len() > query.limit;
        items.truncate(query.limit);
        let next_cursor = if has_more {
            Some(encode_cursor(offset + query.limit)?)
        } else {
            None
        };
        Ok(CatalogPage { items, next_cursor })
    }

    async fn get_published(
        &self,
        id: &CatalogItemId,
    ) -> Result<Option<CatalogItem>, RepositoryError> {
        let row: Option<CatalogItemRow> = sqlx::query_as(
            "SELECT id, identity_digest, name, description, author_name, version, raw_version,
                    repository_url, source_ids_jsonb, provenance_jsonb, install_jsonb, license,
                    default_branch, repository_updated_at, indexed_at, catalog_version, status
             FROM catalog_items WHERE id = $1 AND status = 'published'",
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::internal)?;
        let Some(row) = row else { return Ok(None) };
        let identity = identity_from_url(&row.repository_url)?;
        let repository_url = identity.repository_url().clone();
        let item = CatalogItem {
            id: id.clone(),
            identity,
            name: row.name,
            description: row.description,
            author: crate::domain::catalog::Author {
                name: row.author_name,
            },
            categories: fetch_categories(&self.pool, id.as_str()).await?,
            version: row.version,
            raw_version: row.raw_version,
            repository_url,
            source_ids: row.source_ids_jsonb.0,
            provenance: row.provenance_jsonb.0,
            install: row.install_jsonb.0,
            license: row.license,
            default_branch: row.default_branch,
            repository_updated_at: row.repository_updated_at,
            indexed_at: row.indexed_at,
            catalog_version: CatalogVersion::new(row.catalog_version),
            status: status_from_str(&row.status)?,
        };
        Ok(Some(item))
    }

    async fn find_identity(
        &self,
        identity: &PluginIdentity,
    ) -> Result<Option<CatalogItem>, RepositoryError> {
        let row: Option<CatalogItemRow> = sqlx::query_as(
            "SELECT id, identity_digest, name, description, author_name, version, raw_version,
                    repository_url, source_ids_jsonb, provenance_jsonb, install_jsonb, license,
                    default_branch, repository_updated_at, indexed_at, catalog_version, status
             FROM catalog_items WHERE identity_digest = $1",
        )
        .bind(identity.identity_key())
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::internal)?;
        let Some(row) = row else { return Ok(None) };
        let found_identity = identity_from_url(&row.repository_url)?;
        let repository_url = found_identity.repository_url().clone();
        Ok(Some(CatalogItem {
            id: CatalogItemId::new_public(&row.id),
            identity: found_identity,
            name: row.name,
            description: row.description,
            author: crate::domain::catalog::Author {
                name: row.author_name,
            },
            categories: fetch_categories(&self.pool, &row.id).await?,
            version: row.version,
            raw_version: row.raw_version,
            repository_url,
            source_ids: row.source_ids_jsonb.0,
            provenance: row.provenance_jsonb.0,
            install: row.install_jsonb.0,
            license: row.license,
            default_branch: row.default_branch,
            repository_updated_at: row.repository_updated_at,
            indexed_at: row.indexed_at,
            catalog_version: CatalogVersion::new(row.catalog_version),
            status: status_from_str(&row.status)?,
        }))
    }

    async fn categories(&self) -> Result<Vec<Category>, RepositoryError> {
        let rows: Vec<CategoryRow> = sqlx::query_as(
            "SELECT id, name_zh, name_en, sort_order, enabled FROM categories ORDER BY sort_order",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Self::internal)?;
        Ok(rows
            .into_iter()
            .map(|r| Category {
                id: r.id,
                name_zh: r.name_zh,
                name_en: r.name_en,
                sort_order: r.sort_order,
                enabled: r.enabled,
            })
            .collect())
    }

    async fn sources(&self) -> Result<Vec<SourceDescriptor>, RepositoryError> {
        let rows: Vec<SourceRow> = sqlx::query_as(
            "SELECT id, display_name, kind, endpoint, priority, enabled,
                    last_successful_sync, last_error_jsonb
             FROM sources ORDER BY priority DESC, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Self::internal)?;
        rows.into_iter()
            .map(|r| {
                let endpoint = crate::domain::source::CanonicalHttpsUrl::parse(&r.endpoint)
                    .map_err(|e| {
                        RepositoryError::Internal(format!("stored endpoint invalid: {e}"))
                    })?;
                Ok(SourceDescriptor {
                    id: SourceId::new(r.id),
                    display_name: r.display_name,
                    kind: match r.kind.as_str() {
                        "official" => crate::domain::source::SourceKind::Official,
                        _ => crate::domain::source::SourceKind::Community,
                    },
                    endpoint,
                    priority: r.priority,
                    enabled: r.enabled,
                    capabilities: crate::domain::source::SourceCapabilities {
                        read: true,
                        submission_target: false,
                    },
                    last_successful_sync: r.last_successful_sync,
                    last_error: r.last_error_jsonb.map(|j| j.0),
                })
            })
            .collect()
    }

    async fn set_source_sync_result(
        &self,
        source_id: &SourceId,
        result: Result<SnapshotMeta, PublicSourceError>,
    ) -> Result<(), RepositoryError> {
        match result {
            Ok(meta) => {
                sqlx::query(
                    "UPDATE sources SET last_successful_sync = $1, last_error_jsonb = NULL
                     WHERE id = $2",
                )
                .bind(meta.fetched_at)
                .bind(source_id.as_str())
                .execute(&self.pool)
                .await
                .map_err(Self::internal)?;
            }
            Err(e) => {
                sqlx::query("UPDATE sources SET last_error_jsonb = $1 WHERE id = $2")
                    .bind(Json(&e))
                    .bind(source_id.as_str())
                    .execute(&self.pool)
                    .await
                    .map_err(Self::internal)?;
            }
        }
        Ok(())
    }

    async fn catalog_version(&self) -> Result<Option<CatalogVersion>, RepositoryError> {
        let row = sqlx::query("SELECT version FROM catalog_meta WHERE id = 1")
            .fetch_one(&self.pool)
            .await
            .map_err(Self::internal)?;
        Ok(row
            .get::<Option<String>, _>("version")
            .map(CatalogVersion::new))
    }

    async fn catalog_published_at(&self) -> Result<Option<DateTime<Utc>>, RepositoryError> {
        let row = sqlx::query("SELECT published_at FROM catalog_meta WHERE id = 1")
            .fetch_one(&self.pool)
            .await
            .map_err(Self::internal)?;
        Ok(row.get("published_at"))
    }

    async fn ready(&self) -> Result<bool, RepositoryError> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map(|_| true)
            .map_err(|_| RepositoryError::Internal("database unavailable".into()))
    }

    async fn create_submission(&self, s: &Submission) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO submissions
             (id, actor_id, repository_url, identity_digest, identity_jsonb, name, description,
              categories_jsonb, target_source_id, status, github_meta_jsonb,
              install_hint_jsonb, diagnostics_jsonb, idempotency_key, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
        )
        .bind(s.id.as_str())
        .bind(&s.actor_id)
        .bind(&s.repository_url)
        .bind(s.identity.as_ref().map(|i| i.identity_key()))
        .bind(s.identity.as_ref().map(Json))
        .bind(&s.name)
        .bind(&s.description)
        .bind(Json(&s.categories))
        .bind(s.target_source_id.as_str())
        .bind(s.status.as_str())
        .bind(s.github_meta.as_ref().map(Json))
        .bind(s.install_hint.as_ref().map(Json))
        .bind(Json(&s.diagnostics))
        .bind(&s.idempotency_key)
        .bind(s.created_at)
        .bind(s.updated_at)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                // 区分约束：幂等键 vs open identity（安全审查 M5）。
                let constraint = db.constraint().unwrap_or_default().to_string();
                if constraint.contains("uniq_submissions_open_identity") {
                    RepositoryError::Conflict("open submission for identity exists".into())
                } else if constraint.contains("uniq_submissions_idem") {
                    RepositoryError::Conflict("idempotency key already used".into())
                } else {
                    RepositoryError::Conflict(format!("submission {} exists", s.id))
                }
            }
            other => Self::internal(other),
        })?;
        Ok(())
    }

    async fn get_submission(
        &self,
        id: &SubmissionId,
    ) -> Result<Option<Submission>, RepositoryError> {
        let row: Option<SubmissionRow> = sqlx::query_as(
            "SELECT id, actor_id, repository_url, identity_digest, identity_jsonb, name, description,
                    categories_jsonb, target_source_id, status, github_meta_jsonb,
                    install_hint_jsonb, diagnostics_jsonb, idempotency_key, created_at, updated_at
             FROM submissions WHERE id = $1",
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::internal)?;
        row.map(submission_from_row).transpose()
    }

    async fn list_submissions(
        &self,
        status: Option<SubmissionStatus>,
    ) -> Result<Vec<Submission>, RepositoryError> {
        let rows: Vec<SubmissionRow> = if let Some(status) = status {
            sqlx::query_as(
                "SELECT id, actor_id, repository_url, identity_digest, identity_jsonb, name, description,
                        categories_jsonb, target_source_id, status, github_meta_jsonb,
                        install_hint_jsonb, diagnostics_jsonb, idempotency_key, created_at, updated_at
                 FROM submissions WHERE status = $1 ORDER BY created_at DESC",
            )
            .bind(status.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(Self::internal)?
        } else {
            sqlx::query_as(
                "SELECT id, actor_id, repository_url, identity_digest, identity_jsonb, name, description,
                        categories_jsonb, target_source_id, status, github_meta_jsonb,
                        install_hint_jsonb, diagnostics_jsonb, idempotency_key, created_at, updated_at
                 FROM submissions ORDER BY created_at DESC",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(Self::internal)?
        };
        rows.into_iter().map(submission_from_row).collect()
    }

    async fn update_submission(&self, s: &Submission) -> Result<(), RepositoryError> {
        sqlx::query(
            "UPDATE submissions SET repository_url = $2, identity_digest = $3,
                    identity_jsonb = $4, name = $5, description = $6, categories_jsonb = $7,
                    target_source_id = $8, status = $9, github_meta_jsonb = $10,
                    install_hint_jsonb = $11, diagnostics_jsonb = $12, updated_at = $13
             WHERE id = $1",
        )
        .bind(s.id.as_str())
        .bind(&s.repository_url)
        .bind(s.identity.as_ref().map(|i| i.identity_key()))
        .bind(s.identity.as_ref().map(Json))
        .bind(&s.name)
        .bind(&s.description)
        .bind(Json(&s.categories))
        .bind(s.target_source_id.as_str())
        .bind(s.status.as_str())
        .bind(s.github_meta.as_ref().map(Json))
        .bind(s.install_hint.as_ref().map(Json))
        .bind(Json(&s.diagnostics))
        .bind(s.updated_at)
        .execute(&self.pool)
        .await
        .map_err(Self::internal)?;
        Ok(())
    }

    async fn find_submission_by_identity(
        &self,
        identity: &PluginIdentity,
    ) -> Result<Option<Submission>, RepositoryError> {
        let row: Option<SubmissionRow> = sqlx::query_as(
            "SELECT id, actor_id, repository_url, identity_digest, identity_jsonb, name, description,
                    categories_jsonb, target_source_id, status, github_meta_jsonb,
                    install_hint_jsonb, diagnostics_jsonb, idempotency_key, created_at, updated_at
             FROM submissions WHERE identity_digest = $1",
        )
        .bind(identity.identity_key())
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::internal)?;
        row.map(submission_from_row).transpose()
    }

    async fn find_submission_by_idempotency(
        &self,
        actor_id: &str,
        key: &str,
    ) -> Result<Option<Submission>, RepositoryError> {
        let row: Option<SubmissionRow> = sqlx::query_as(
            "SELECT id, actor_id, repository_url, identity_digest, identity_jsonb, name, description,
                    categories_jsonb, target_source_id, status, github_meta_jsonb,
                    install_hint_jsonb, diagnostics_jsonb, idempotency_key, created_at, updated_at
             FROM submissions WHERE actor_id = $1 AND idempotency_key = $2",
        )
        .bind(actor_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::internal)?;
        row.map(submission_from_row).transpose()
    }

    async fn append_audit(&self, e: &AuditEvent) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO audit_events (id, actor, action, target, detail_jsonb, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&e.id)
        .bind(&e.actor)
        .bind(&e.action)
        .bind(&e.target)
        .bind(Json(&e.detail))
        .bind(e.created_at)
        .execute(&self.pool)
        .await
        .map_err(Self::internal)?;
        Ok(())
    }

    async fn set_item_status(
        &self,
        id: &CatalogItemId,
        status: CatalogItemStatus,
    ) -> Result<(), RepositoryError> {
        let mut tx = self.pool.begin().await.map_err(Self::internal)?;
        let result = sqlx::query("UPDATE catalog_items SET status = $1 WHERE id = $2")
            .bind(status_str(status))
            .bind(id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(Self::internal)?;
        if result.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!("item {id}")));
        }
        let version = Self::bump_version_tx(&mut tx).await?;
        // 安全审查 minor 6：隐藏推进整个目录的版本（缓存一致性，
        // 与 in-memory 实现一致）。
        sqlx::query("UPDATE catalog_items SET catalog_version = $1")
            .bind(version.as_str())
            .execute(&mut *tx)
            .await
            .map_err(Self::internal)?;
        tx.commit().await.map_err(Self::internal)?;
        Ok(())
    }

    async fn upsert_published_item(&self, item: &CatalogItem) -> Result<(), RepositoryError> {
        // N2 复核修复：投稿发布不得复活人工下架/拒绝项（S1 语义补全）。
        // 安全复核问题 3：status 检查并入同一事务（FOR UPDATE），消除
        // 查询与写入之间的 TOCTOU 窗口。
        let mut tx = self.pool.begin().await.map_err(Self::internal)?;
        let existing_status: Option<String> =
            sqlx::query("SELECT status FROM catalog_items WHERE identity_digest = $1 FOR UPDATE")
                .bind(item.identity.identity_key())
                .fetch_optional(&mut *tx)
                .await
                .map_err(Self::internal)?
                .map(|r| r.get("status"));
        if matches!(
            existing_status.as_deref(),
            Some("hidden") | Some("rejected")
        ) {
            return Err(RepositoryError::Conflict(
                "item is hidden or rejected; cannot republish".into(),
            ));
        }
        let version = Self::bump_version_tx(&mut tx).await?;
        let now = Utc::now();
        let mut item = item.clone();
        item.status = CatalogItemStatus::Published;
        item.catalog_version = version.clone();
        item.indexed_at = now;
        Self::insert_item_tx(&mut tx, &item, &version, now).await?;
        tx.commit().await.map_err(Self::internal)?;
        Ok(())
    }

    async fn record_sync_run(&self, run: &SyncRun) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO sync_runs (id, source_id, started_at, finished_at, status, error_summary, items_count, conflicts_jsonb)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&run.id)
        .bind(run.source_id.as_str())
        .bind(run.started_at)
        .bind(run.finished_at)
        .bind(&run.status)
        .bind(&run.error_summary)
        .bind(run.items_count as i64)
        .bind(Json(&run.conflicts))
        .execute(&self.pool)
        .await
        .map_err(Self::internal)?;
        Ok(())
    }

    async fn update_sync_run(&self, run: &SyncRun) -> Result<(), RepositoryError> {
        sqlx::query(
            "UPDATE sync_runs SET status = $2, error_summary = $3, items_count = $4,
                    conflicts_jsonb = $5, finished_at = $6
             WHERE id = $1",
        )
        .bind(&run.id)
        .bind(&run.status)
        .bind(&run.error_summary)
        .bind(run.items_count as i64)
        .bind(Json(&run.conflicts))
        .bind(run.finished_at)
        .execute(&self.pool)
        .await
        .map_err(Self::internal)?;
        Ok(())
    }

    async fn sync_runs(&self, limit: usize) -> Result<Vec<SyncRun>, RepositoryError> {
        let rows = sqlx::query(
            "SELECT id, source_id, started_at, finished_at, status, error_summary, items_count, conflicts_jsonb
             FROM sync_runs ORDER BY started_at DESC LIMIT $1",
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(Self::internal)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(SyncRun {
                id: row.get("id"),
                source_id: SourceId::new(row.get::<String, _>("source_id")),
                started_at: row.get("started_at"),
                finished_at: row.get("finished_at"),
                status: row.get("status"),
                error_summary: row.get("error_summary"),
                items_count: row.get::<i64, _>("items_count") as usize,
                conflicts: serde_json::from_value(row.get("conflicts_jsonb")).unwrap_or_default(),
            });
        }
        Ok(out)
    }
}

async fn fetch_categories(pool: &PgPool, item_id: &str) -> Result<Vec<String>, RepositoryError> {
    let rows = sqlx::query(
        "SELECT category_id FROM plugin_categories WHERE plugin_id = $1 ORDER BY category_id",
    )
    .bind(item_id)
    .fetch_all(pool)
    .await
    .map_err(PostgresCatalog::internal)?;
    Ok(rows
        .iter()
        .map(|r| r.get::<String, _>("category_id"))
        .collect())
}

fn status_str(s: CatalogItemStatus) -> &'static str {
    match s {
        CatalogItemStatus::Pending => "pending",
        CatalogItemStatus::Published => "published",
        CatalogItemStatus::Hidden => "hidden",
        CatalogItemStatus::Rejected => "rejected",
    }
}

fn submission_from_row(row: SubmissionRow) -> Result<Submission, RepositoryError> {
    Ok(Submission {
        id: SubmissionId::new(row.id),
        actor_id: row.actor_id,
        repository_url: row.repository_url,
        identity: row.identity_jsonb.map(|j| j.0),
        name: row.name,
        description: row.description,
        categories: row.categories_jsonb.0,
        target_source_id: SourceId::new(row.target_source_id),
        status: submission_status_from_str(&row.status)?,
        github_meta: row.github_meta_jsonb.map(|j| j.0),
        install_hint: row.install_hint_jsonb.map(|j| j.0),
        diagnostics: row.diagnostics_jsonb.0,
        idempotency_key: row.idempotency_key,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}
