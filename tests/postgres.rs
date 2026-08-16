//! PostgreSQL repository 集成测试（D6 / §14.5）。
//! 需要运行中的 PostgreSQL；未设置 `DSHC_HUB_TEST_DATABASE_URL` 时跳过。

use std::sync::Arc;

use chrono::Utc;
use dshc_hub::adapters::postgres_catalog::PostgresCatalog;
use dshc_hub::application::repository::CatalogRepository;
use dshc_hub::domain::catalog::{
    CatalogItem, CatalogItemStatus, CatalogQuery, CatalogVersion, SourceId,
};
use dshc_hub::domain::identity::CanonicalGithubUrl;
use dshc_hub::domain::source::{
    CanonicalHttpsUrl, SourceCapabilities, SourceDescriptor, SourceKind,
};
use dshc_hub::domain::submission::{AuditEvent, Submission, SubmissionId, SubmissionStatus};

fn test_db_url() -> Option<String> {
    std::env::var("DSHC_HUB_TEST_DATABASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
}

fn descriptor(id: &str) -> SourceDescriptor {
    SourceDescriptor::new(
        SourceId::new(id),
        format!("Source {id}"),
        SourceKind::Community,
        CanonicalHttpsUrl::parse("https://example.org/feed.json").unwrap(),
        10,
        true,
        SourceCapabilities {
            read: true,
            submission_target: false,
        },
    )
}

fn make_item(name: &str, url: &str) -> CatalogItem {
    use dshc_hub::application::aggregation_service::normalize_entry;
    use dshc_hub::domain::source::RawPluginEntry;
    let raw = RawPluginEntry {
        name: name.into(),
        description: "desc".into(),
        author: None,
        categories: vec!["agent".into()],
        version: None,
        repository_url: url.into(),
        license: None,
        manifest_path: None,
        instructions_url: None,
    };
    let entry = normalize_entry(&raw).item.unwrap();
    let mut item = CatalogItem::from_identity(entry.identity.clone());
    item.name = entry.name;
    item.description = entry.description;
    item.author = dshc_hub::domain::catalog::Author { name: entry.author };
    item.categories = entry.categories;
    item.install = entry.install;
    item.source_ids = vec![SourceId::new("official")];
    item.status = CatalogItemStatus::Pending;
    item
}

async fn publish_count(repo: &Arc<dyn CatalogRepository>) -> usize {
    repo.list_published(&CatalogQuery {
        limit: 100,
        ..Default::default()
    })
    .await
    .unwrap()
    .items
    .len()
}

#[tokio::test]
async fn postgres_repository_roundtrip() {
    let Some(url) = test_db_url() else {
        eprintln!("SKIP: DSHC_HUB_TEST_DATABASE_URL not set");
        return;
    };
    let repo: Arc<dyn CatalogRepository> = Arc::new(PostgresCatalog::connect(&url).await.unwrap());
    repo.ensure_sources(&[descriptor("official")])
        .await
        .unwrap();

    // 空库发布。
    let v1 = repo.publish(&[]).await.unwrap();
    assert!(v1.as_str().starts_with("cat_"));

    // 发布 + 查询 + 详情 + identity 查找。
    let item = make_item("Postgres Plugin", "https://github.com/pg/plugin");
    let item2 = make_item("Second", "https://github.com/pg/second");
    let version = repo.publish(&[item.clone(), item2.clone()]).await.unwrap();
    assert_ne!(
        version.as_str(),
        v1.as_str(),
        "catalog version must be monotonic"
    );

    let page = repo.list_published(&CatalogQuery::default()).await.unwrap();
    assert_eq!(page.items.len(), 2);

    let found = repo
        .get_published(&item.id)
        .await
        .unwrap()
        .expect("item must exist");
    assert_eq!(found.name, "Postgres Plugin");
    assert_eq!(found.status, CatalogItemStatus::Published);
    assert_eq!(found.catalog_version.as_str(), version.as_str());

    let by_identity = repo
        .find_identity(&item.identity)
        .await
        .unwrap()
        .expect("identity lookup must work");
    assert_eq!(by_identity.id, item.id);

    // §11 投影重建语义：publish 用给定集合替换快照来源条目。
    let mut updated = item.clone();
    updated.name = "Renamed".into();
    repo.publish(&[updated]).await.unwrap();
    // item2 不在新投影中且非投稿/人工状态 → 被替换移除。
    assert_eq!(publish_count(&repo).await, 1);
    let found = repo.get_published(&item.id).await.unwrap().unwrap();
    assert_eq!(found.name, "Renamed");

    // 隐藏（soft state，§12.3）后不出现在公开查询。
    repo.set_item_status(&item.id, CatalogItemStatus::Hidden)
        .await
        .unwrap();
    assert_eq!(publish_count(&repo).await, 0);
    assert!(repo.get_published(&item.id).await.unwrap().is_none());

    // 审查 H2/S1 回归：隐藏状态在下次 publish 重建后保留。
    repo.publish(&[make_item("Renamed", "https://github.com/pg/plugin")])
        .await
        .unwrap();
    assert_eq!(
        publish_count(&repo).await,
        0,
        "hidden item must stay hidden"
    );
    assert!(repo.get_published(&item.id).await.unwrap().is_none());

    // 分类。
    let cats = repo.categories().await.unwrap();
    assert!(cats.iter().any(|c| c.id == "agent"));

    // ready / version。
    assert!(repo.ready().await.unwrap());
    assert!(repo.catalog_version().await.unwrap().is_some());
    assert!(repo.catalog_published_at().await.unwrap().is_some());
}

#[tokio::test]
async fn postgres_publish_preserves_submission_categories() {
    // 复核 N1 回归：publish 重建后，投稿发布项的分类必须保留。
    let Some(url) = test_db_url() else {
        eprintln!("SKIP: DSHC_HUB_TEST_DATABASE_URL not set");
        return;
    };
    let repo: Arc<dyn CatalogRepository> = Arc::new(PostgresCatalog::connect(&url).await.unwrap());
    repo.ensure_sources(&[descriptor("official")])
        .await
        .unwrap();

    let url = CanonicalGithubUrl::parse("https://github.com/user/cat-sub").unwrap();
    let identity = dshc_hub::domain::identity::PluginIdentity::from_github("user", "cat-sub", url);
    let mut sub_item = CatalogItem::from_identity(identity);
    sub_item.name = "Cat Sub".into();
    sub_item.description = "d".into();
    sub_item.author = dshc_hub::domain::catalog::Author {
        name: "user".into(),
    };
    sub_item.categories = vec!["agent".into(), "ui".into()];
    sub_item.source_ids = vec![SourceId::new("official")];
    sub_item
        .provenance
        .push(dshc_hub::domain::catalog::ProvenanceEntry {
            source_id: SourceId::new("official"),
            revision: "submission:sub_1".into(),
            synced_at: Utc::now(),
            field_sources: Default::default(),
        });
    repo.upsert_published_item(&sub_item).await.unwrap();

    // 一次空投影发布（重建路径）。
    repo.publish(&[]).await.unwrap();

    let page = repo
        .list_published(&CatalogQuery {
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1, "submission item must survive publish");
    assert_eq!(
        page.items[0].categories,
        vec!["agent".to_string(), "ui".to_string()],
        "N1: categories must survive publish rebuild"
    );
    // 分类过滤仍命中。
    let filtered = repo
        .list_published(&CatalogQuery {
            limit: 100,
            categories: vec!["agent".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(filtered.items.len(), 1);
}

#[tokio::test]
async fn postgres_submission_roundtrip() {
    let Some(url) = test_db_url() else {
        eprintln!("SKIP: DSHC_HUB_TEST_DATABASE_URL not set");
        return;
    };
    let repo: Arc<dyn CatalogRepository> = Arc::new(PostgresCatalog::connect(&url).await.unwrap());

    let url = CanonicalGithubUrl::parse("https://github.com/user/sub-plugin").unwrap();
    let identity =
        dshc_hub::domain::identity::PluginIdentity::from_github("user", "sub-plugin", url);
    let sub = Submission::new(
        SubmissionId::generate(),
        "github:user".into(),
        "https://github.com/user/sub-plugin".into(),
        identity.clone(),
        SourceId::new("official"),
        Utc::now(),
        None,
    );
    repo.create_submission(&sub).await.unwrap();

    // 按 identity 找到。
    let found = repo
        .find_submission_by_identity(&identity)
        .await
        .unwrap()
        .expect("submission must be found");
    assert_eq!(found.id, sub.id);
    assert_eq!(found.status, SubmissionStatus::Received);

    // 状态流转并更新。
    let mut updated = found.clone();
    updated.set_status(SubmissionStatus::Validated).unwrap();
    updated
        .set_status(SubmissionStatus::AwaitingReview)
        .unwrap();
    updated.updated_at = Utc::now();
    repo.update_submission(&updated).await.unwrap();
    let again = repo.get_submission(&sub.id).await.unwrap().unwrap();
    assert_eq!(again.status, SubmissionStatus::AwaitingReview);

    // 幂等键查找。
    let keyed = Submission::new(
        SubmissionId::generate(),
        "github:user".into(),
        "https://github.com/user/other".into(),
        identity.clone(),
        SourceId::new("official"),
        Utc::now(),
        Some("idem-1".into()),
    );
    repo.create_submission(&keyed).await.unwrap();
    let by_key = repo
        .find_submission_by_idempotency("github:user", "idem-1")
        .await
        .unwrap()
        .expect("idempotency lookup must work");
    assert_eq!(by_key.id, keyed.id);

    // 列表过滤。
    let awaiting = repo
        .list_submissions(Some(SubmissionStatus::AwaitingReview))
        .await
        .unwrap();
    assert!(awaiting.iter().any(|s| s.id == sub.id));

    // 审计。
    let event = AuditEvent::new(
        "admin",
        "test_action",
        sub.id.as_str(),
        serde_json::json!({ "k": 1 }),
        Utc::now(),
    );
    repo.append_audit(&event).await.unwrap();
    let _ = CatalogVersion::new("unused");
}
