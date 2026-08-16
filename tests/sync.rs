//! 同步服务测试（§14.3 / §4.2）：单 source 失败保留 last-known-good、
//! 条件请求复用、跨 source 合并、失败比例阈值。

use std::sync::Arc;
use std::time::Duration;

use dshc_hub::adapters::http_json_source::HttpJsonSource;
use dshc_hub::adapters::in_memory_catalog::InMemoryCatalog;
use dshc_hub::application::repository::CatalogRepository;
use dshc_hub::application::sync_service::SyncService;
use dshc_hub::application::time::UtcClock;
use dshc_hub::domain::catalog::{CatalogQuery, SourceId};
use dshc_hub::domain::source::{
    CanonicalHttpsUrl, SourceCapabilities, SourceDescriptor, SourceKind, SourceReader,
};
use dshc_hub::observability::Metrics;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn descriptor(id: &str, endpoint: &str, priority: i32) -> SourceDescriptor {
    SourceDescriptor::new(
        SourceId::new(id),
        format!("Source {id}"),
        SourceKind::Community,
        CanonicalHttpsUrl::parse(endpoint).unwrap(),
        priority,
        true,
        SourceCapabilities {
            read: true,
            submission_target: false,
        },
    )
}

fn feed(id: &str, revision: &str, entries: Vec<(&str, &str)>) -> String {
    let plugins = entries
        .iter()
        .map(|(name, url)| {
            format!(r#"{{"name": "{name}", "description": "desc", "repository_url": "{url}"}}"#)
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"{{"schema_version":1,"source":{{"id":"{id}"}},"revision":"{revision}","plugins":[{plugins}]}}"#
    )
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
async fn single_source_sync_publishes_catalog() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed(
            "official",
            "rev-1",
            vec![("Plugin A", "https://github.com/a/plugin-a")],
        )))
        .mount(&server)
        .await;

    let repo: Arc<dyn CatalogRepository> = Arc::new(InMemoryCatalog::new());
    repo.ensure_sources(&[descriptor("official", &server.uri(), 100)])
        .await
        .unwrap();
    let reader: Box<dyn SourceReader> = Box::new(
        HttpJsonSource::new(
            descriptor("official", &server.uri(), 100),
            1024 * 1024,
            3,
            Duration::from_secs(5),
        )
        .unwrap(),
    );
    let sync = SyncService::new(
        repo.clone(),
        Arc::new(UtcClock),
        Arc::new(Metrics::new().unwrap()),
    );
    let report = sync.run_sync(&[reader], None).await.unwrap();
    assert!(report.per_source[0].ok);
    assert!(report.catalog_version.is_some());
    assert_eq!(publish_count(&repo).await, 1);

    // 再次同步（unchanged 304 语义由 adapter 层处理；这里验证可重复执行）。
    let reader2: Box<dyn SourceReader> = Box::new(
        HttpJsonSource::new(
            descriptor("official", &server.uri(), 100),
            1024 * 1024,
            3,
            Duration::from_secs(5),
        )
        .unwrap(),
    );
    let report = sync.run_sync(&[reader2], None).await.unwrap();
    assert!(report.per_source[0].ok);
    assert_eq!(publish_count(&repo).await, 1);
}

#[tokio::test]
async fn source_failure_keeps_last_known_good() {
    // §4.2：单次同步失败不能让用户看到空市场。
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed(
            "official",
            "rev-1",
            vec![("Plugin A", "https://github.com/a/plugin-a")],
        )))
        .mount(&server)
        .await;

    let repo: Arc<dyn CatalogRepository> = Arc::new(InMemoryCatalog::new());
    repo.ensure_sources(&[descriptor("official", &server.uri(), 100)])
        .await
        .unwrap();
    let sync = SyncService::new(
        repo.clone(),
        Arc::new(UtcClock),
        Arc::new(Metrics::new().unwrap()),
    );
    let reader: Box<dyn SourceReader> = Box::new(
        HttpJsonSource::new(
            descriptor("official", &server.uri(), 100),
            1024 * 1024,
            3,
            Duration::from_secs(5),
        )
        .unwrap(),
    );
    sync.run_sync(&[reader], None).await.unwrap();
    assert_eq!(publish_count(&repo).await, 1);

    // source 现在不可用（500）→ 同步失败，但已发布目录保留。
    let server2 = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server2)
        .await;
    repo.ensure_sources(&[descriptor("official", &server2.uri(), 100)])
        .await
        .unwrap();
    let reader2: Box<dyn SourceReader> = Box::new(
        HttpJsonSource::new(
            descriptor("official", &server2.uri(), 100),
            1024 * 1024,
            3,
            Duration::from_secs(5),
        )
        .unwrap(),
    );
    let report = sync.run_sync(&[reader2], None).await.unwrap();
    assert!(!report.per_source[0].ok);
    // 失败后保留 last-known-good。
    assert_eq!(publish_count(&repo).await, 1);
    // source 标记 degraded。
    let sources = repo.sources().await.unwrap();
    assert!(sources[0].last_error.is_some());
}

#[tokio::test]
async fn all_sources_failing_keeps_catalog_untouched() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let repo: Arc<dyn CatalogRepository> = Arc::new(InMemoryCatalog::new());
    repo.ensure_sources(&[descriptor("official", &server.uri(), 100)])
        .await
        .unwrap();
    let sync = SyncService::new(
        repo.clone(),
        Arc::new(UtcClock),
        Arc::new(Metrics::new().unwrap()),
    );
    let reader: Box<dyn SourceReader> = Box::new(
        HttpJsonSource::new(
            descriptor("official", &server.uri(), 100),
            1024 * 1024,
            3,
            Duration::from_secs(5),
        )
        .unwrap(),
    );
    // 首次同步失败：目录为空且无版本（不产生空版本发布）。
    let report = sync.run_sync(&[reader], None).await.unwrap();
    assert!(!report.per_source[0].ok);
    assert!(report.catalog_version.is_none());
    assert_eq!(publish_count(&repo).await, 0);
}

#[tokio::test]
async fn cross_source_priority_merge_via_sync() {
    // 同一仓库来自两个 source：高优先级取胜，provenance 保留并集。
    let low = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed(
            "community",
            "r1",
            vec![("Same Plugin", "https://github.com/shared/plugin")],
        )))
        .mount(&low)
        .await;
    let high = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed(
            "official",
            "r2",
            vec![("Official Name", "https://github.com/shared/plugin")],
        )))
        .mount(&high)
        .await;

    let repo: Arc<dyn CatalogRepository> = Arc::new(InMemoryCatalog::new());
    repo.ensure_sources(&[
        descriptor("community", &low.uri(), 10),
        descriptor("official", &high.uri(), 100),
    ])
    .await
    .unwrap();
    let sync = SyncService::new(
        repo.clone(),
        Arc::new(UtcClock),
        Arc::new(Metrics::new().unwrap()),
    );
    let readers: Vec<Box<dyn SourceReader>> = vec![
        Box::new(
            HttpJsonSource::new(
                descriptor("community", &low.uri(), 10),
                1024 * 1024,
                3,
                Duration::from_secs(5),
            )
            .unwrap(),
        ),
        Box::new(
            HttpJsonSource::new(
                descriptor("official", &high.uri(), 100),
                1024 * 1024,
                3,
                Duration::from_secs(5),
            )
            .unwrap(),
        ),
    ];
    let report = sync.run_sync(&readers, None).await.unwrap();
    assert!(report.per_source.iter().all(|s| s.ok));
    assert_eq!(publish_count(&repo).await, 1);

    let page = repo
        .list_published(&CatalogQuery {
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap();
    let item = &page.items[0];
    // 高优先级 source 的名字取胜（§7.2 第 1 条）。
    assert_eq!(item.name, "Official Name");
    // source_ids / provenance 并集（§7.2 第 4 条）。
    assert_eq!(item.source_ids.len(), 2);
    assert_eq!(item.provenance.len(), 2);
}

#[tokio::test]
async fn validation_failure_ratio_rejects_snapshot() {
    // §13：超过失败比例阈值时整份 snapshot 不发布。
    let server = MockServer::start().await;
    let bad_feed = r#"{"schema_version":1,"source":{"id":"official"},"revision":"r3","plugins":[
            {"name":"bad1","description":"d","repository_url":"https://evil.example/x1"},
            {"name":"bad2","description":"d","repository_url":"https://evil.example/x2"},
            {"name":"good","description":"d","repository_url":"https://github.com/a/good"}
        ]}"#
    .to_string();
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(bad_feed))
        .mount(&server)
        .await;

    let repo: Arc<dyn CatalogRepository> = Arc::new(InMemoryCatalog::new());
    repo.ensure_sources(&[descriptor("official", &server.uri(), 100)])
        .await
        .unwrap();
    let sync = SyncService::new(
        repo.clone(),
        Arc::new(UtcClock),
        Arc::new(Metrics::new().unwrap()),
    );
    let reader: Box<dyn SourceReader> = Box::new(
        HttpJsonSource::new(
            descriptor("official", &server.uri(), 100),
            1024 * 1024,
            3,
            Duration::from_secs(5),
        )
        .unwrap(),
    );
    let report = sync.run_sync(&[reader], None).await.unwrap();
    assert!(!report.per_source[0].ok);
    assert_eq!(
        report.per_source[0].error.as_ref().unwrap().code,
        "validation_failed_ratio"
    );
    assert_eq!(publish_count(&repo).await, 0);
}

#[tokio::test]
async fn publish_preserves_hidden_and_submission_items() {
    // 审查 H2/S1 回归：重建目录不得撤销人工下架（§12.3），
    // 不得删除投稿发布项（不在任何 source 快照中）。
    use chrono::Utc;
    use dshc_hub::domain::catalog::{CatalogItem, CatalogItemStatus};
    use dshc_hub::domain::submission::AuditEvent;
    use dshc_hub::domain::submission::SubmissionId;

    let repo: Arc<dyn CatalogRepository> = Arc::new(InMemoryCatalog::new());
    let snap = dshc_hub::domain::source::RawPluginEntry {
        name: "Feed Item".into(),
        description: "d".into(),
        author: None,
        categories: vec![],
        version: None,
        repository_url: "https://github.com/feed/item".into(),
        license: None,
        manifest_path: None,
        instructions_url: None,
    };
    let out = dshc_hub::application::aggregation_service::normalize_entry(&snap);
    let entry = out.item.unwrap();
    let mut feed_item = CatalogItem::from_identity(entry.identity.clone());
    feed_item.name = entry.name.clone();
    feed_item.description = entry.description.clone();
    feed_item.author = dshc_hub::domain::catalog::Author {
        name: entry.author.clone(),
    };
    feed_item.categories = entry.categories.clone();
    feed_item.install = entry.install.clone();
    feed_item.source_ids = vec![SourceId::new("official")];
    feed_item.status = CatalogItemStatus::Pending;

    // 投稿发布项（provenance 标记 submission:）。
    let url =
        dshc_hub::domain::identity::CanonicalGithubUrl::parse("https://github.com/user/submitted")
            .unwrap();
    let sub_identity =
        dshc_hub::domain::identity::PluginIdentity::from_github("user", "submitted", url);
    let mut sub_item = CatalogItem::from_identity(sub_identity.clone());
    sub_item.name = "Submitted".into();
    sub_item.description = "d".into();
    sub_item.author = dshc_hub::domain::catalog::Author {
        name: "user".into(),
    };
    sub_item.categories = vec!["agent".into()];
    sub_item.source_ids = vec![SourceId::new("official")];
    sub_item
        .provenance
        .push(dshc_hub::domain::catalog::ProvenanceEntry {
            source_id: SourceId::new("official"),
            revision: "submission:sub_123".into(),
            synced_at: Utc::now(),
            field_sources: Default::default(),
        });

    repo.publish(&[feed_item.clone(), sub_item.clone()])
        .await
        .unwrap();
    assert_eq!(publish_count(&repo).await, 2);

    // 下架 feed_item。
    repo.set_item_status(&feed_item.id, CatalogItemStatus::Hidden)
        .await
        .unwrap();
    assert_eq!(publish_count(&repo).await, 1);

    // 重新发布（仅 feed 来源投影）→ 隐藏保持、投稿项保留。
    repo.publish(&[feed_item.clone()]).await.unwrap();
    let page = repo
        .list_published(&CatalogQuery {
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap();
    let ids: Vec<_> = page.items.iter().map(|i| i.id.as_str()).collect();
    assert!(
        ids.contains(&sub_item.id.as_str()),
        "submission item must survive"
    );
    assert!(
        !ids.contains(&feed_item.id.as_str()),
        "hidden item must stay hidden"
    );

    let hidden = repo.get_published(&feed_item.id).await.unwrap().is_none();
    assert!(hidden);

    // 审计事件仍然写入。
    let event = AuditEvent::new("admin", "test", "x", serde_json::json!({}), Utc::now());
    repo.append_audit(&event).await.unwrap();
    let _ = SubmissionId::generate();
}
