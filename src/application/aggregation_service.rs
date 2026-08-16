//! 聚合、去重和冲突处理（§7）。
//!
//! 数据流（§4.2）：URL 归一化 → 元数据校验 → identity 计算 → source 内去重
//! → 跨 source 合并 → category 映射 → 排序字段计算。

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use semver::Version;

use crate::domain::catalog::{
    Author, CatalogItem, CatalogItemStatus, CatalogVersion, InstallHint, MergeConflict,
    ProvenanceEntry, SourceId,
};
use crate::domain::category::map_categories;
use crate::domain::identity::{CanonicalGithubUrl, PluginIdentity};
use crate::domain::source::RawPluginEntry;
use crate::domain::submission::Diagnostic;

/// 字段长度限制（§12.2：所有 source 输入都经过长度、Unicode、控制字符限制）。
pub const MAX_NAME_LEN: usize = 200;
pub const MAX_DESCRIPTION_LEN: usize = 4000;
pub const MAX_AUTHOR_LEN: usize = 100;

/// 归一化后的候选条目。
#[derive(Debug, Clone)]
pub struct NormalizedEntry {
    pub identity: PluginIdentity,
    pub name: String,
    pub description: String,
    pub author: String,
    pub categories: Vec<String>,
    pub version: Option<String>,
    pub raw_version: Option<String>,
    pub repository_url: CanonicalGithubUrl,
    pub license: Option<String>,
    pub repository_updated_at: Option<DateTime<Utc>>,
    pub install: InstallHint,
}

/// 归一化结果：`item` 为 None 表示硬拒绝。
#[derive(Debug, Clone)]
pub struct NormalizeOutcome {
    pub item: Option<NormalizedEntry>,
    pub diagnostics: Vec<Diagnostic>,
}

fn clean_text(value: &str, max_len: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(max_len)
        .collect()
}

/// 简单 HTML 探测：拒绝 `<`/`>` 直接出现在文本中（§12.2：不保存未经处理的 HTML）。
fn contains_html_meta(s: &str) -> bool {
    s.contains('<') || s.contains('>')
}

/// §6.2 → §7：单条 feed 记录的归一化。失败不 panic，返回诊断。
pub fn normalize_entry(raw: &RawPluginEntry) -> NormalizeOutcome {
    let mut diagnostics = vec![];

    // 1. 仓库 URL 规范化（§5.2）。
    let url = match CanonicalGithubUrl::parse(&raw.repository_url) {
        Ok(u) => u,
        Err(e) => {
            diagnostics.push(
                Diagnostic::error("invalid_repository_url", e.to_string())
                    .with_field("repository_url"),
            );
            return NormalizeOutcome {
                item: None,
                diagnostics,
            };
        }
    };

    // 2. 名称必须非空。
    if raw.name.trim().is_empty() {
        diagnostics.push(
            Diagnostic::error("missing_name", "plugin name must not be empty").with_field("name"),
        );
        return NormalizeOutcome {
            item: None,
            diagnostics,
        };
    }
    if contains_html_meta(&raw.name) {
        diagnostics.push(
            Diagnostic::error("html_not_allowed", "name must be plain text").with_field("name"),
        );
        return NormalizeOutcome {
            item: None,
            diagnostics,
        };
    }

    // 3. 描述与作者清理（控制字符剔除、HTML 拒绝、长度截断并诊断）。
    let description = clean_text(&raw.description, MAX_DESCRIPTION_LEN);
    if contains_html_meta(&raw.description) {
        diagnostics.push(
            Diagnostic::error("html_not_allowed", "description must be plain text")
                .with_field("description"),
        );
        return NormalizeOutcome {
            item: None,
            diagnostics,
        };
    }
    if raw.description.chars().count() > MAX_DESCRIPTION_LEN {
        diagnostics.push(
            Diagnostic::warning(
                "description_truncated",
                "description exceeded length limit and was truncated",
            )
            .with_field("description"),
        );
    }

    let author_name = raw
        .author
        .as_ref()
        .map(|a| a.name.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| url.owner().to_string());
    if contains_html_meta(&author_name) {
        diagnostics.push(
            Diagnostic::error("html_not_allowed", "author must be plain text").with_field("author"),
        );
        return NormalizeOutcome {
            item: None,
            diagnostics,
        };
    }
    let author_name = clean_text(&author_name, MAX_AUTHOR_LEN);

    // 4. category 映射（§5.4）。
    let categories = map_categories(&raw.categories);

    // 5. 版本：合法 SemVer 存入 version，原始字符串另存 raw_version（§5.3）。
    //    原始串长度上限（安全审查 minor 4）。
    let (version, raw_version) = match raw.version.as_deref() {
        Some(v) if !v.trim().is_empty() => {
            let raw_v = clean_text(v.trim(), 200);
            match Version::parse(&raw_v) {
                Ok(parsed) => (Some(parsed.to_string()), Some(raw_v)),
                Err(_) => {
                    diagnostics.push(
                        Diagnostic::warning(
                            "invalid_version",
                            "version is not valid SemVer; kept as raw text",
                        )
                        .with_field("version"),
                    );
                    (None, Some(raw_v))
                }
            }
        }
        _ => (None, None),
    };

    // 6. license 清理。
    let license = raw
        .license
        .as_deref()
        .map(|s| clean_text(s.trim(), 200))
        .filter(|s| !s.is_empty())
        .filter(|s| !contains_html_meta(s));

    // 7. 安装规格：feed 提供的 manifest 路径/说明 URL 只是候选建议（§5.3 与 §6.2 张力点），
    //    必须由 manifest parser 校验后才可置为 Auto（见 github adapter 与投稿服务）。
    let mut install = InstallHint::manual();
    if let Some(p) = raw.manifest_path.as_deref() {
        let p = clean_text(p.trim(), 500);
        if !p.is_empty() && !contains_html_meta(&p) {
            install.manifest_path = Some(p);
        }
    }
    install.instructions_url = raw
        .instructions_url
        .as_deref()
        .filter(|u| is_https_url(u))
        .map(|u| clean_text(u.trim(), 2048))
        .filter(|u| !u.is_empty());

    // 8. identity。
    let identity = PluginIdentity::from_github(url.owner(), url.repo(), url.clone());

    NormalizeOutcome {
        item: Some(NormalizedEntry {
            identity,
            name: clean_text(&raw.name, MAX_NAME_LEN),
            description,
            author: author_name,
            categories,
            version,
            raw_version,
            repository_url: url,
            license,
            repository_updated_at: None,
            install,
        }),
        diagnostics,
    }
}

fn is_https_url(u: &str) -> bool {
    crate::domain::source::CanonicalHttpsUrl::parse(u).is_ok()
}

/// §7.1 Source 内去重：同一 snapshot 相同 identity 保留第一条，合并非冲突
/// category，冲突字段生成诊断；涉及 repository URL / owner / project 的冲突
/// 在归一化阶段已被拒绝（identity 由三元组派生，同名不同链接是两个 identity，
/// 不做静默合并，§5.2）。
pub fn dedupe_within_snapshot(
    items: Vec<NormalizedEntry>,
) -> (Vec<NormalizedEntry>, Vec<Diagnostic>) {
    let mut by_key: HashMap<String, NormalizedEntry> = HashMap::new();
    let mut diagnostics = vec![];

    for item in items {
        match by_key.get_mut(item.identity.identity_key()) {
            None => {
                by_key.insert(item.identity.identity_key().to_string(), item);
            }
            Some(existing) => {
                // 合并非冲突 category。
                for c in &item.categories {
                    if !existing.categories.contains(c) {
                        existing.categories.push(c.clone());
                    }
                }
                // 冲突字段诊断（§7.1：不能静默选择不确定的安装信息）。
                if existing.description != item.description {
                    diagnostics.push(Diagnostic::warning(
                        "description_conflict",
                        "duplicate entries disagree on description; first entry wins",
                    ));
                }
                if existing.raw_version != item.raw_version {
                    diagnostics.push(Diagnostic::warning(
                        "version_conflict",
                        "duplicate entries disagree on version; first entry wins",
                    ));
                }
                if existing.install != item.install {
                    diagnostics.push(Diagnostic::warning(
                        "install_conflict",
                        "duplicate entries disagree on install info; first entry wins",
                    ));
                }
                if existing.name != item.name {
                    diagnostics.push(Diagnostic::warning(
                        "name_conflict",
                        "duplicate entries disagree on name; first entry wins",
                    ));
                }
            }
        }
    }

    let mut deduped: Vec<_> = by_key.into_values().collect();
    deduped.sort_by(|a, b| a.identity.identity_key().cmp(b.identity.identity_key()));
    (deduped, diagnostics)
}

/// 跨 source 合并的输入。
#[derive(Debug, Clone)]
pub struct MergeInput {
    pub source_id: SourceId,
    pub priority: i32,
    pub revision: String,
    pub synced_at: DateTime<Utc>,
    pub items: Vec<NormalizedEntry>,
}

/// §7.2 跨 source 合并：
/// 合并规则（§7.2）：
/// 1. source priority 高者优先；2. 同 priority 以 source ID 字典序稳定裁决；
/// 3. categories 取所有已验证 source 的并集；4. source_ids/provenance 并集；
/// 5. 安全相关字段只取胜出 source；6. 高优先级空字段可回填低优先级非空字段，
///    并记录字段来源；7. 冲突写入 diagnostics。
pub fn merge_across_sources(
    inputs: &[MergeInput],
    now: DateTime<Utc>,
    catalog_version: &CatalogVersion,
) -> (Vec<CatalogItem>, Vec<MergeConflict>) {
    let mut groups: HashMap<String, Vec<&MergeInput>> = HashMap::new();
    for input in inputs {
        for item in &input.items {
            groups
                .entry(item.identity.identity_key().to_string())
                .or_default()
                .push(input);
        }
    }

    let mut conflicts = vec![];
    let mut out = Vec::with_capacity(groups.len());

    for (identity_key, sources) in groups {
        // 按 (priority desc, source id asc) 稳定裁决（§7.2 第 1/2 条）。
        let mut ordered: Vec<&MergeInput> = sources;
        ordered.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.source_id.as_str().cmp(b.source_id.as_str()))
        });

        let winner = ordered[0];
        let winner_item = winner
            .items
            .iter()
            .find(|i| i.identity.identity_key() == identity_key)
            .expect("group membership implies item exists");

        let mut field_sources: HashMap<String, String> = HashMap::new();

        // 高优先级字段为空时回填低优先级非空字段，并记录字段来源（§7.2 第 6 条）。
        let mut name = winner_item.name.clone();
        let mut description = winner_item.description.clone();
        let mut version = winner_item.version.clone();
        let mut raw_version = winner_item.raw_version.clone();
        let mut license = winner_item.license.clone();
        let mut repository_updated_at = winner_item.repository_updated_at;
        let mut install = winner_item.install.clone();

        for lower in ordered.iter().skip(1) {
            let lower_item = lower
                .items
                .iter()
                .find(|i| i.identity.identity_key() == identity_key)
                .expect("group membership implies item exists");
            fill_field(
                &mut name,
                &lower_item.name,
                lower.source_id.as_str(),
                "name",
                &mut field_sources,
            );
            fill_field(
                &mut description,
                &lower_item.description,
                lower.source_id.as_str(),
                "description",
                &mut field_sources,
            );
            fill_field(
                &mut version,
                &lower_item.version,
                lower.source_id.as_str(),
                "version",
                &mut field_sources,
            );
            fill_field(
                &mut raw_version,
                &lower_item.raw_version,
                lower.source_id.as_str(),
                "raw_version",
                &mut field_sources,
            );
            fill_field(
                &mut license,
                &lower_item.license,
                lower.source_id.as_str(),
                "license",
                &mut field_sources,
            );
            if repository_updated_at.is_none() && lower_item.repository_updated_at.is_some() {
                repository_updated_at = lower_item.repository_updated_at;
                field_sources.insert(
                    "repository_updated_at".into(),
                    lower.source_id.as_str().into(),
                );
            }
            // install 回填必须记录真实来源（§7.2 第 6 条）：比较回填前后状态。
            let install_before = install.clone();
            install.fill_from(&lower_item.install);
            if install.install_mode != install_before.install_mode
                || install.package_name != install_before.package_name
            {
                field_sources.insert("install".into(), lower.source_id.as_str().into());
            }
            if install.instructions_url != install_before.instructions_url {
                field_sources.insert("instructions_url".into(), lower.source_id.as_str().into());
            }
        }

        // categories 并集（§7.2 第 3 条）。
        let mut categories: Vec<String> = vec![];
        for s in &ordered {
            let item = s
                .items
                .iter()
                .find(|i| i.identity.identity_key() == identity_key)
                .expect("group membership implies item exists");
            for c in &item.categories {
                if !categories.contains(c) {
                    categories.push(c.clone());
                }
            }
        }

        // source_ids 与 provenance 并集（§7.2 第 4 条）。
        let mut source_ids: Vec<SourceId> = vec![];
        let mut provenance: Vec<ProvenanceEntry> = vec![];
        for (idx, s) in ordered.iter().enumerate() {
            if !source_ids.contains(&s.source_id) {
                source_ids.push(s.source_id.clone());
            }
            provenance.push(ProvenanceEntry {
                source_id: s.source_id.clone(),
                revision: s.revision.clone(),
                synced_at: s.synced_at,
                field_sources: if idx == 0 {
                    field_sources.clone() // 胜出 source 记录字段级来源（§7.2 第 6 条）
                } else {
                    HashMap::new()
                },
            });
        }

        // 冲突诊断：任何字段不一致都生成记录（§7.2 第 7 条）。
        for s in ordered.iter().skip(1) {
            let item = s
                .items
                .iter()
                .find(|i| i.identity.identity_key() == identity_key)
                .expect("group membership implies item exists");
            if item.description != winner_item.description {
                conflicts.push(conflict(&identity_key, "description", s, winner));
            }
            if item.raw_version != winner_item.raw_version {
                conflicts.push(conflict(&identity_key, "version", s, winner));
            }
            if item.name != winner_item.name {
                conflicts.push(conflict(&identity_key, "name", s, winner));
            }
            if item.license != winner_item.license {
                conflicts.push(conflict(&identity_key, "license", s, winner));
            }
            if item.install != winner_item.install {
                conflicts.push(conflict(&identity_key, "install", s, winner));
            }
        }

        let item = CatalogItem {
            id: crate::domain::catalog::CatalogItemId::from_identity_digest(&identity_key),
            identity: winner_item.identity.clone(),
            name,
            description,
            author: Author {
                name: winner_item.author.clone(),
            },
            categories,
            version,
            raw_version,
            repository_url: winner_item.repository_url.clone(),
            source_ids,
            provenance,
            install,
            license,
            default_branch: None,
            repository_updated_at,
            indexed_at: now,
            catalog_version: catalog_version.clone(),
            status: CatalogItemStatus::Pending,
        };
        out.push(item);
    }

    // 稳定排序（§7.3：locale-independent normalized key + identity tie-break）。
    out.sort_by(|a, b| {
        sort_key(&a.name, a.identity.identity_key())
            .cmp(&sort_key(&b.name, b.identity.identity_key()))
    });
    (out, conflicts)
}

/// 目标字段为空（None / 空字符串）时用低优先级 source 的非空字段回填，
/// 并记录字段来源（§7.2 第 6 条）。
fn conflict(identity_key: &str, field: &str, s: &MergeInput, winner: &MergeInput) -> MergeConflict {
    MergeConflict {
        identity_key: identity_key.to_string(),
        field: field.to_string(),
        message: format!(
            "source '{}' {field} differs from winner '{}'",
            s.source_id.as_str(),
            winner.source_id.as_str()
        ),
    }
}

fn fill_field<T: Clone + IsEmpty>(
    target: &mut T,
    candidate: &T,
    source_id: &str,
    field: &str,
    field_sources: &mut HashMap<String, String>,
) {
    if target.is_empty() && !candidate.is_empty() {
        *target = candidate.clone();
        field_sources.insert(field.to_string(), source_id.to_string());
    }
}

trait IsEmpty {
    fn is_empty(&self) -> bool;
}

impl IsEmpty for String {
    fn is_empty(&self) -> bool {
        String::is_empty(self)
    }
}

impl<T> IsEmpty for Option<T> {
    fn is_empty(&self) -> bool {
        self.is_none()
    }
}

/// §7.3 排序键：locale-independent normalized key（NFC + case-fold），
/// `identity_key` 作为最终 tie-breaker。
pub fn sort_key(name: &str, identity_key: &str) -> (String, String) {
    (
        crate::domain::identity::case_fold(name),
        identity_key.to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(
        name: &str,
        url: &str,
        version: Option<&str>,
        categories: Vec<&str>,
        desc: &str,
    ) -> RawPluginEntry {
        RawPluginEntry {
            name: name.to_string(),
            description: desc.to_string(),
            author: None,
            categories: categories.into_iter().map(|s| s.to_string()).collect(),
            version: version.map(|s| s.to_string()),
            repository_url: url.to_string(),
            license: None,
            manifest_path: None,
            instructions_url: None,
        }
    }

    #[test]
    fn rejects_bad_url() {
        let out = normalize_entry(&raw("P", "https://evil.example/x", None, vec![], "d"));
        assert!(out.item.is_none());
        assert_eq!(out.diagnostics[0].code, "invalid_repository_url");
    }

    #[test]
    fn rejects_html_and_control_chars() {
        let out = normalize_entry(&raw(
            "<script>",
            "https://github.com/a/b",
            None,
            vec![],
            "ok",
        ));
        assert!(out.item.is_none());
        let out = normalize_entry(&raw("ok", "https://github.com/a/b", None, vec![], "<img>"));
        assert!(out.item.is_none());
        let out = normalize_entry(&raw(
            "ok",
            "https://github.com/a/b",
            None,
            vec![],
            "desc\u{0001}",
        ));
        assert!(out.item.is_some());
        assert_eq!(out.item.unwrap().description, "desc");
    }

    #[test]
    fn maps_categories_and_versions() {
        let out = normalize_entry(&raw(
            "P",
            "https://github.com/a/b",
            Some("1.2.3-beta"),
            vec!["agent", "unknown"],
            "d",
        ));
        let item = out.item.unwrap();
        assert_eq!(item.categories, vec!["agent", "other"]);
        assert_eq!(item.version.as_deref(), Some("1.2.3-beta"));
        assert_eq!(item.raw_version.as_deref(), Some("1.2.3-beta"));

        let out = normalize_entry(&raw(
            "P",
            "https://github.com/a/b",
            Some("not-semver"),
            vec![],
            "d",
        ));
        assert!(out.item.is_some());
        assert!(out.item.as_ref().unwrap().version.is_none());
        assert_eq!(
            out.item.as_ref().unwrap().raw_version.as_deref(),
            Some("not-semver")
        );
        assert!(out.diagnostics.iter().any(|d| d.code == "invalid_version"));
    }

    #[test]
    fn dedupe_keeps_first_and_merges_categories() {
        let e1 = normalize_entry(&raw("P", "https://github.com/a/b", None, vec!["ui"], "d1"))
            .item
            .unwrap();
        let e2 = normalize_entry(&raw(
            "P",
            "https://github.com/a/b",
            None,
            vec!["agent"],
            "d1",
        ))
        .item
        .unwrap();
        let (items, diags) = dedupe_within_snapshot(vec![e1.clone(), e2]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].categories, vec!["ui", "agent"]);
        assert!(diags.is_empty());

        let e3 = normalize_entry(&raw(
            "P",
            "https://github.com/a/b",
            None,
            vec![],
            "different",
        ))
        .item
        .unwrap();
        let (_, diags) = dedupe_within_snapshot(vec![e1, e3]);
        assert!(diags.iter().any(|d| d.code == "description_conflict"));
    }

    #[test]
    fn same_name_different_url_not_merged() {
        let a = normalize_entry(&raw("P", "https://github.com/a/b", None, vec![], "d"))
            .item
            .unwrap();
        let b = normalize_entry(&raw("P", "https://github.com/a/c", None, vec![], "d"))
            .item
            .unwrap();
        let (items, _) = dedupe_within_snapshot(vec![a, b]);
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn cross_source_priority_merge() {
        let now = Utc::now();
        let version = CatalogVersion::new("cat_v1");
        let low = MergeInput {
            source_id: SourceId::new("community"),
            priority: 1,
            revision: "r1".into(),
            synced_at: now,
            items: vec![normalize_entry(&raw(
                "P",
                "https://github.com/a/b",
                Some("9.9.9"),
                vec!["agent"],
                "low desc",
            ))
            .item
            .unwrap()],
        };
        let high = MergeInput {
            source_id: SourceId::new("official"),
            priority: 100,
            revision: "r2".into(),
            synced_at: now,
            items: vec![normalize_entry(&raw(
                "P",
                "https://github.com/a/b",
                Some("1.0.0"),
                vec!["ui"],
                "high desc",
            ))
            .item
            .unwrap()],
        };
        let (items, _) = merge_across_sources(&[low, high], now, &version);
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.version.as_deref(), Some("1.0.0"));
        assert_eq!(item.description, "high desc");
        // categories 并集。
        assert!(item.categories.contains(&"ui".to_string()));
        assert!(item.categories.contains(&"agent".to_string()));
        // provenance 并集。
        assert_eq!(item.source_ids.len(), 2);
        assert_eq!(item.provenance.len(), 2);
    }

    #[test]
    fn lower_priority_fills_empty_fields_with_field_sources() {
        let now = Utc::now();
        let version = CatalogVersion::new("cat_v1");
        let low = MergeInput {
            source_id: SourceId::new("community"),
            priority: 1,
            revision: "r1".into(),
            synced_at: now,
            items: vec![normalize_entry(&raw(
                "P",
                "https://github.com/a/b",
                Some("9.9.9"),
                vec![],
                "from community",
            ))
            .item
            .unwrap()],
        };
        // 高优先级描述为空。
        let mut high_raw = raw("P", "https://github.com/a/b", None, vec![], "");
        high_raw.license = Some("MIT".into());
        let high = MergeInput {
            source_id: SourceId::new("official"),
            priority: 100,
            revision: "r2".into(),
            synced_at: now,
            items: vec![normalize_entry(&high_raw).item.unwrap()],
        };
        let (items, _) = merge_across_sources(&[low, high], now, &version);
        let item = &items[0];
        assert_eq!(item.description, "from community");
        assert_eq!(item.license.as_deref(), Some("MIT"));
    }

    #[test]
    fn no_implicit_latest_wins() {
        // §7.2：不使用"最新更新时间自动覆盖一切"的隐式规则。
        let now = Utc::now();
        let version = CatalogVersion::new("cat_v1");
        let a = MergeInput {
            source_id: SourceId::new("aaa"),
            priority: 1,
            revision: "newer".into(),
            synced_at: now,
            items: vec![normalize_entry(&raw(
                "P",
                "https://github.com/a/b",
                Some("2.0.0"),
                vec![],
                "newer",
            ))
            .item
            .unwrap()],
        };
        let b = MergeInput {
            source_id: SourceId::new("bbb"),
            priority: 1,
            revision: "older".into(),
            synced_at: now - chrono::Duration::days(30),
            items: vec![normalize_entry(&raw(
                "P",
                "https://github.com/a/b",
                Some("1.0.0"),
                vec![],
                "older",
            ))
            .item
            .unwrap()],
        };
        // 同 priority：字典序稳定裁决，aaa 胜。
        let (items, _) = merge_across_sources(&[a, b], now, &version);
        assert_eq!(items[0].version.as_deref(), Some("2.0.0"));
    }
}
