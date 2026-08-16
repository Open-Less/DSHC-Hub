//! 投稿服务（§8.3 / §9）：GitHub OAuth 身份 + 校验 + 人工审核状态机 +
//! 审核动作审计 + 第三方转交引导（D3 / D7）。

use std::sync::Arc;

use crate::application::github_gateway::{parse_package_name, GithubGateway};
use crate::application::repository::CatalogRepository;
use crate::application::time::Clock;
use crate::domain::catalog::{
    Author, CatalogItem, CatalogItemId, CatalogItemStatus, CatalogVersion, InstallHint,
    InstallMode, ProvenanceEntry, SourceId,
};
use crate::domain::category::map_categories;
use crate::domain::identity::CanonicalGithubUrl;
use crate::domain::submission::{
    Actor, ActorRole, AuditEvent, Diagnostic, Submission, SubmissionId, SubmissionStatus,
    SubmitPlugin,
};
use crate::error::{RepositoryError, SubmissionError};
use crate::observability::Metrics;

#[derive(Debug, Clone)]
pub struct SubmissionReceipt {
    pub submission_id: SubmissionId,
    pub status: SubmissionStatus,
    pub duplicate: bool,
}

#[derive(Debug, Clone)]
pub struct SubmissionStatusView {
    pub submission: Submission,
    pub can_forward: bool,
}

/// 第三方 source 转交引导配置（D7 GuidanceTarget）。
#[derive(Debug, Clone)]
pub struct GuidanceSpec {
    pub source_id: SourceId,
    pub display_name: String,
    pub url: String,
    pub template_kind: String,
    pub template: Option<String>,
}

#[derive(Debug, Clone)]
pub struct GuidancePayload {
    pub target_source_id: SourceId,
    pub target_url: String,
    pub content: String,
    pub content_kind: String,
}

pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// 用户提交字段校验（§9.1 / §12.2，审查 M3）：拒绝控制字符、HTML、
/// 超长；与聚合通道的约束一致。
fn validate_user_text(value: &str, field: &str, max_len: usize) -> Result<String, SubmissionError> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    if v.chars().any(char::is_control) {
        return Err(SubmissionError::invalid(
            format!("invalid_{field}"),
            format!("{field} contains control characters"),
        ));
    }
    if v.contains('<') || v.contains('>') {
        return Err(SubmissionError::invalid(
            format!("invalid_{field}"),
            format!("{field} must be plain text (HTML is not allowed)"),
        ));
    }
    if v.chars().count() > max_len {
        return Err(SubmissionError::invalid(
            format!("invalid_{field}"),
            format!("{field} exceeds {max_len} characters"),
        ));
    }
    Ok(v.to_string())
}

/// 发布兜底时的防御性清洗（用户字段此时已过 validate_user_text，
/// 此处仅做纵深防御）。
fn sanitize_text(value: &str, max_len: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(max_len)
        .collect::<String>()
        .replace(['<', '>'], "")
}

const DEFAULT_TEMPLATE: &str = "## Plugin submission

- Name: {{name}}
- Repository: {{repository_url}}
- Description: {{description}}
- Categories: {{categories}}
- Author: {{author}}";

/// 渲染转交模板（占位符：{{name}} {{repository_url}} {{description}}
/// {{categories}} {{author}} {{source_id}}）。适配器层 re-export 见
/// `adapters::guidance_target`。
pub fn render_guidance(spec: &GuidanceSpec, sub: &Submission) -> GuidancePayload {
    let author = sub
        .identity
        .as_ref()
        .map(|i| i.owner_key().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let body = spec
        .template
        .clone()
        .unwrap_or_else(|| DEFAULT_TEMPLATE.to_string());
    let content = body
        .replace("{{name}}", sub.name.as_deref().unwrap_or(""))
        .replace("{{repository_url}}", &sub.repository_url)
        .replace("{{description}}", sub.description.as_deref().unwrap_or(""))
        .replace("{{categories}}", &sub.categories.join(", "))
        .replace("{{author}}", &author)
        .replace("{{source_id}}", sub.target_source_id.as_str());
    GuidancePayload {
        target_source_id: spec.source_id.clone(),
        target_url: spec.url.clone(),
        content,
        content_kind: spec.template_kind.clone(),
    }
}

#[async_trait::async_trait]
pub trait SubmissionCommands: Send + Sync {
    async fn submit(
        &self,
        actor: &Actor,
        cmd: &SubmitPlugin,
    ) -> Result<SubmissionReceipt, SubmissionError>;
    async fn get_status(
        &self,
        id: &SubmissionId,
        actor: &Actor,
    ) -> Result<SubmissionStatusView, SubmissionError>;
    /// 用户修改后重新提交（needs_changes → received，§9.1）。
    async fn update(
        &self,
        id: &SubmissionId,
        actor: &Actor,
        cmd: &SubmitPlugin,
    ) -> Result<SubmissionReceipt, SubmissionError>;
    async fn forward(
        &self,
        id: &SubmissionId,
        actor: &Actor,
    ) -> Result<GuidancePayload, SubmissionError>;
    async fn list_guidance_targets(&self) -> Vec<GuidanceSpec>;
    async fn list(
        &self,
        actor: &Actor,
        status: Option<SubmissionStatus>,
    ) -> Result<Vec<Submission>, SubmissionError>;
    async fn accept(&self, id: &SubmissionId, actor: &Actor) -> Result<(), SubmissionError>;
    async fn reject(
        &self,
        id: &SubmissionId,
        actor: &Actor,
        reason: &str,
    ) -> Result<(), SubmissionError>;
    async fn needs_changes(
        &self,
        id: &SubmissionId,
        actor: &Actor,
        reason: &str,
    ) -> Result<(), SubmissionError>;
    async fn publish_submission(
        &self,
        id: &SubmissionId,
        actor: &Actor,
    ) -> Result<CatalogItemId, SubmissionError>;
    async fn hide(&self, id: &CatalogItemId, actor: &Actor) -> Result<(), SubmissionError>;
    async fn unhide(&self, id: &CatalogItemId, actor: &Actor) -> Result<(), SubmissionError>;
}

pub struct SubmissionService {
    repo: Arc<dyn CatalogRepository>,
    github: Arc<dyn GithubGateway>,
    clock: Arc<dyn Clock>,
    metrics: Arc<Metrics>,
    guidance: Vec<GuidanceSpec>,
}

impl SubmissionService {
    pub fn new(
        repo: Arc<dyn CatalogRepository>,
        github: Arc<dyn GithubGateway>,
        clock: Arc<dyn Clock>,
        metrics: Arc<Metrics>,
        guidance: Vec<GuidanceSpec>,
    ) -> Self {
        SubmissionService {
            repo,
            github,
            clock,
            metrics,
            guidance,
        }
    }

    fn internal(e: RepositoryError) -> SubmissionError {
        SubmissionError::Internal(e.to_string())
    }

    async fn audit(&self, actor: &Actor, action: &str, target: &str, detail: serde_json::Value) {
        let now = self.clock.now();
        let event = AuditEvent::new(&actor.id, action, target, detail, now);
        if let Err(e) = self.repo.append_audit(&event).await {
            tracing::warn!(error = %e, "failed to persist audit event");
        }
    }

    /// 拉取 GitHub 元数据并尽力校验 manifest（§9.1），失败不阻塞审核流程。
    async fn run_validation(&self, sub: &mut Submission) {
        let identity = match &sub.identity {
            Some(i) => i.clone(),
            None => return,
        };
        let owner = identity.owner_key().to_string();
        let repo = identity.project_key().to_string();

        match self.github.repo_metadata(&owner, &repo).await {
            Ok(meta) => {
                let mut diags = Vec::new();
                if meta.archived {
                    diags.push(Diagnostic::warning(
                        "repository_archived",
                        "repository is archived; review carefully",
                    ));
                }
                let canonical = meta.full_name.to_lowercase();
                let expected = format!("{owner}/{repo}");
                if canonical != expected {
                    diags.push(
                        Diagnostic::warning(
                            "canonical_redirect",
                            format!("GitHub canonical name is '{}', not '{expected}'; identity keeps the submitted URL", meta.full_name),
                        )
                        .with_field("repository_url"),
                    );
                }
                // 只使用 default_branch 且路径固定的 manifest 探测（D5：字段由 manifest parser 生成）。
                if let Some(branch) = meta.default_branch.clone() {
                    match self
                        .github
                        .raw_file(&owner, &repo, &branch, "package.json")
                        .await
                    {
                        Ok(Some(bytes)) => {
                            if let Some(pkg) = parse_package_name(&bytes) {
                                sub.install_hint = Some(InstallHint {
                                    package_name: Some(pkg),
                                    manifest_path: Some("package.json".to_string()),
                                    install_mode: InstallMode::Auto,
                                    verified_at: Some(self.clock.now()),
                                    instructions_url: None,
                                });
                            } else {
                                diags.push(Diagnostic::warning("manifest_unreadable", "package.json found but could not be parsed as a plugin manifest"));
                            }
                        }
                        Ok(None) => {
                            diags.push(Diagnostic::warning(
                                "manifest_not_found",
                                "no package.json manifest found in default branch",
                            ));
                        }
                        Err(e) => {
                            diags.push(Diagnostic::warning(
                                "manifest_fetch_failed",
                                format!("could not fetch manifest: {e}"),
                            ));
                        }
                    }
                }
                sub.github_meta = Some(meta);
                sub.diagnostics.extend(diags);
            }
            Err(e) => {
                sub.diagnostics.push(Diagnostic::warning(
                    "github_unreachable",
                    format!("could not verify repository on GitHub: {e}"),
                ));
            }
        }
    }
}

#[async_trait::async_trait]
impl SubmissionCommands for SubmissionService {
    async fn submit(
        &self,
        actor: &Actor,
        cmd: &SubmitPlugin,
    ) -> Result<SubmissionReceipt, SubmissionError> {
        // 幂等键（§8.3）。
        if let Some(key) = cmd.idempotency_key.as_deref().filter(|k| !k.is_empty()) {
            if let Some(existing) = self
                .repo
                .find_submission_by_idempotency(&actor.id, key)
                .await
                .map_err(Self::internal)?
            {
                return Ok(SubmissionReceipt {
                    submission_id: existing.id,
                    status: existing.status,
                    duplicate: true,
                });
            }
        }

        // 1. URL 规范化（§5.2 / §8.3）。
        let url = CanonicalGithubUrl::parse(&cmd.repository_url).map_err(|e| {
            SubmissionError::invalid(
                "invalid_repository_url",
                format!("repository_url must be a public HTTPS GitHub repository: {e}"),
            )
        })?;
        let identity = crate::domain::identity::PluginIdentity::from_github(
            url.owner(),
            url.repo(),
            url.clone(),
        );

        // 2. 重复 identity 检测（§8.3）。
        if let Some(item) = self
            .repo
            .find_identity(&identity)
            .await
            .map_err(Self::internal)?
        {
            return Err(SubmissionError::invalid(
                "duplicate_repository",
                format!(
                    "this repository is already in the catalog (item {})",
                    item.id
                ),
            ));
        }
        if let Some(existing) = self
            .repo
            .find_submission_by_identity(&identity)
            .await
            .map_err(Self::internal)?
        {
            let open = matches!(
                existing.status,
                SubmissionStatus::Received
                    | SubmissionStatus::Validated
                    | SubmissionStatus::AwaitingReview
                    | SubmissionStatus::Accepted
            );
            if open {
                return Err(SubmissionError::Duplicate {
                    existing_id: existing.id,
                });
            }
        }

        let now = self.clock.now();
        let target_source_id = match &cmd.target_source_id {
            Some(id) if !id.is_empty() => SourceId::new(id.clone()),
            _ => SourceId::new("official"),
        };
        // 幂等键长度上限（安全审查 M3）。
        if let Some(key) = cmd.idempotency_key.as_deref() {
            if key.chars().count() > MAX_IDEMPOTENCY_KEY_LEN {
                return Err(SubmissionError::invalid(
                    "invalid_idempotency_key",
                    format!("idempotency_key exceeds {MAX_IDEMPOTENCY_KEY_LEN} characters"),
                ));
            }
        }
        let mut sub = Submission::new(
            SubmissionId::generate(),
            actor.id.clone(),
            cmd.repository_url.clone(),
            identity,
            target_source_id.clone(),
            now,
            cmd.idempotency_key.clone(),
        );
        // 用户 name/description 与聚合通道同等校验（§9.1 / §12.2，审查 M3）。
        if let Some(name) = cmd.name.as_deref() {
            if !name.trim().is_empty() {
                sub.name = Some(validate_user_text(
                    name,
                    "name",
                    crate::application::aggregation_service::MAX_NAME_LEN,
                )?);
            }
        }
        if let Some(desc) = cmd.description.as_deref() {
            if !desc.trim().is_empty() {
                sub.description = Some(validate_user_text(
                    desc,
                    "description",
                    crate::application::aggregation_service::MAX_DESCRIPTION_LEN,
                )?);
            }
        }
        if !cmd.categories.is_empty() {
            sub.categories = map_categories(&cmd.categories);
        }

        // 3. 创建（received）。存储层对幂等键/重复 identity 做原子兜底
        //（安全审查 M5 TOCTOU 竞态）。
        if let Err(e) = self.repo.create_submission(&sub).await {
            match e {
                RepositoryError::Conflict(_) => {
                    // 幂等键已存在 → 幂等返回既有记录。
                    if let Some(key) = sub.idempotency_key.as_deref() {
                        if let Some(existing) = self
                            .repo
                            .find_submission_by_idempotency(&actor.id, key)
                            .await
                            .map_err(Self::internal)?
                        {
                            return Ok(SubmissionReceipt {
                                submission_id: existing.id,
                                status: existing.status,
                                duplicate: true,
                            });
                        }
                    }
                    // open identity 已存在 → 重复提交。
                    if let Some(identity) = &sub.identity {
                        if let Some(existing) = self
                            .repo
                            .find_submission_by_identity(identity)
                            .await
                            .map_err(Self::internal)?
                        {
                            let open = matches!(
                                existing.status,
                                SubmissionStatus::Received
                                    | SubmissionStatus::Validated
                                    | SubmissionStatus::AwaitingReview
                                    | SubmissionStatus::Accepted
                            );
                            if open {
                                return Err(SubmissionError::Duplicate {
                                    existing_id: existing.id,
                                });
                            }
                        }
                    }
                    return Err(SubmissionError::Internal("submission conflict".into()));
                }
                other => return Err(Self::internal(other)),
            }
        }
        self.metrics.submission_event("created");

        // 4. 校验（received → validated → awaiting_review）。
        self.run_validation(&mut sub).await;
        let _ = sub.set_status(SubmissionStatus::Validated);
        let _ = sub.set_status(SubmissionStatus::AwaitingReview);
        sub.updated_at = self.clock.now();
        self.repo
            .update_submission(&sub)
            .await
            .map_err(Self::internal)?;
        self.metrics.submission_event("awaiting_review");

        self.audit(
            actor,
            "submission_created",
            sub.id.as_str(),
            serde_json::json!({ "status": sub.status.as_str(), "target_source_id": sub.target_source_id.as_str() }),
        )
        .await;

        Ok(SubmissionReceipt {
            submission_id: sub.id,
            status: sub.status,
            duplicate: false,
        })
    }

    async fn get_status(
        &self,
        id: &SubmissionId,
        actor: &Actor,
    ) -> Result<SubmissionStatusView, SubmissionError> {
        let sub = self
            .repo
            .get_submission(id)
            .await
            .map_err(Self::internal)?
            .ok_or(SubmissionError::NotFound)?;
        if sub.actor_id != actor.id && actor.role != ActorRole::Admin {
            return Err(SubmissionError::Forbidden);
        }
        let can_forward = self
            .guidance
            .iter()
            .any(|g| g.source_id == sub.target_source_id);
        Ok(SubmissionStatusView {
            submission: sub,
            can_forward,
        })
    }

    async fn update(
        &self,
        id: &SubmissionId,
        actor: &Actor,
        cmd: &SubmitPlugin,
    ) -> Result<SubmissionReceipt, SubmissionError> {
        let mut sub = self
            .repo
            .get_submission(id)
            .await
            .map_err(Self::internal)?
            .ok_or(SubmissionError::NotFound)?;
        if sub.actor_id != actor.id && actor.role != ActorRole::Admin {
            return Err(SubmissionError::Forbidden);
        }
        if sub.status != SubmissionStatus::NeedsChanges && sub.status != SubmissionStatus::Received
        {
            return Err(SubmissionError::invalid(
                "invalid_state",
                format!(
                    "submission is in state '{}' and cannot be edited",
                    sub.status.as_str()
                ),
            ));
        }
        if !cmd.repository_url.trim().is_empty() && cmd.repository_url.trim() != sub.repository_url
        {
            let url = CanonicalGithubUrl::parse(&cmd.repository_url)
                .map_err(|e| SubmissionError::invalid("invalid_repository_url", e.to_string()))?;
            let identity = crate::domain::identity::PluginIdentity::from_github(
                url.owner(),
                url.repo(),
                url.clone(),
            );
            // 复核 N2：改 URL 前预检 open identity（排除自身），
            // 避免撞上 uniq_submissions_open_identity 变成 500。
            if let Some(existing) = self
                .repo
                .find_submission_by_identity(&identity)
                .await
                .map_err(Self::internal)?
            {
                if existing.id != sub.id
                    && matches!(
                        existing.status,
                        SubmissionStatus::Received
                            | SubmissionStatus::Validated
                            | SubmissionStatus::AwaitingReview
                            | SubmissionStatus::Accepted
                    )
                {
                    return Err(SubmissionError::Duplicate {
                        existing_id: existing.id,
                    });
                }
            }
            sub.repository_url = cmd.repository_url.trim().to_string();
            sub.identity = Some(identity);
        }
        if let Some(name) = cmd.name.as_deref() {
            if !name.trim().is_empty() {
                sub.name = Some(validate_user_text(
                    name,
                    "name",
                    crate::application::aggregation_service::MAX_NAME_LEN,
                )?);
            }
        }
        if let Some(desc) = cmd.description.as_deref() {
            if !desc.trim().is_empty() {
                sub.description = Some(validate_user_text(
                    desc,
                    "description",
                    crate::application::aggregation_service::MAX_DESCRIPTION_LEN,
                )?);
            }
        }
        if !cmd.categories.is_empty() {
            sub.categories = map_categories(&cmd.categories);
        }
        // needs_changes → received（§9.1），随后重新校验。
        let _ = sub.set_status(SubmissionStatus::Received);
        sub.diagnostics.clear();
        sub.updated_at = self.clock.now();
        self.run_validation(&mut sub).await;
        let _ = sub.set_status(SubmissionStatus::Validated);
        let _ = sub.set_status(SubmissionStatus::AwaitingReview);
        sub.updated_at = self.clock.now();
        self.repo
            .update_submission(&sub)
            .await
            .map_err(Self::internal)?;
        self.audit(
            actor,
            "submission_resubmitted",
            sub.id.as_str(),
            serde_json::json!({ "status": sub.status.as_str() }),
        )
        .await;
        Ok(SubmissionReceipt {
            submission_id: sub.id,
            status: sub.status,
            duplicate: false,
        })
    }

    async fn forward(
        &self,
        id: &SubmissionId,
        actor: &Actor,
    ) -> Result<GuidancePayload, SubmissionError> {
        let sub = self
            .repo
            .get_submission(id)
            .await
            .map_err(Self::internal)?
            .ok_or(SubmissionError::NotFound)?;
        if sub.actor_id != actor.id && actor.role != ActorRole::Admin {
            return Err(SubmissionError::Forbidden);
        }
        let spec = self
            .guidance
            .iter()
            .find(|g| g.source_id == sub.target_source_id)
            .ok_or_else(|| {
                SubmissionError::invalid(
                    "no_guidance_target",
                    "this target source does not accept guided submissions",
                )
            })?;

        // 只生成模板/链接，绝不把"已生成提交模板"误标为"已提交"（§9.2 / D7）。
        let payload = render_guidance(spec, &sub);
        self.audit(
            actor,
            "guidance_generated",
            sub.id.as_str(),
            serde_json::json!({ "target_source_id": spec.source_id.as_str() }),
        )
        .await;
        Ok(payload)
    }

    async fn list_guidance_targets(&self) -> Vec<GuidanceSpec> {
        self.guidance.clone()
    }

    async fn list(
        &self,
        actor: &Actor,
        status: Option<SubmissionStatus>,
    ) -> Result<Vec<Submission>, SubmissionError> {
        if actor.role != ActorRole::Admin {
            return Err(SubmissionError::Forbidden);
        }
        self.repo
            .list_submissions(status)
            .await
            .map_err(Self::internal)
    }

    async fn accept(&self, id: &SubmissionId, actor: &Actor) -> Result<(), SubmissionError> {
        let mut sub = self.require_admin_submission(id, actor).await?;
        sub.set_status(SubmissionStatus::Accepted)
            .map_err(|e| SubmissionError::invalid("invalid_state", e))?;
        sub.updated_at = self.clock.now();
        self.repo
            .update_submission(&sub)
            .await
            .map_err(Self::internal)?;
        self.metrics.submission_event("accepted");
        self.audit(
            actor,
            "submission_accepted",
            sub.id.as_str(),
            serde_json::json!({}),
        )
        .await;
        Ok(())
    }

    async fn reject(
        &self,
        id: &SubmissionId,
        actor: &Actor,
        reason: &str,
    ) -> Result<(), SubmissionError> {
        let mut sub = self.require_admin_submission(id, actor).await?;
        if reason.trim().is_empty() {
            return Err(SubmissionError::invalid(
                "missing_reason",
                "a rejection reason is required",
            ));
        }
        sub.set_status(SubmissionStatus::Rejected)
            .map_err(|e| SubmissionError::invalid("invalid_state", e))?;
        sub.updated_at = self.clock.now();
        self.repo
            .update_submission(&sub)
            .await
            .map_err(Self::internal)?;
        self.metrics.submission_event("rejected");
        self.audit(
            actor,
            "submission_rejected",
            sub.id.as_str(),
            serde_json::json!({ "reason": reason }),
        )
        .await;
        Ok(())
    }

    async fn needs_changes(
        &self,
        id: &SubmissionId,
        actor: &Actor,
        reason: &str,
    ) -> Result<(), SubmissionError> {
        let mut sub = self.require_admin_submission(id, actor).await?;
        if reason.trim().is_empty() {
            return Err(SubmissionError::invalid(
                "missing_reason",
                "a reason is required",
            ));
        }
        sub.set_status(SubmissionStatus::NeedsChanges)
            .map_err(|e| SubmissionError::invalid("invalid_state", e))?;
        sub.updated_at = self.clock.now();
        self.repo
            .update_submission(&sub)
            .await
            .map_err(Self::internal)?;
        self.audit(
            actor,
            "submission_needs_changes",
            sub.id.as_str(),
            serde_json::json!({ "reason": reason }),
        )
        .await;
        Ok(())
    }

    async fn publish_submission(
        &self,
        id: &SubmissionId,
        actor: &Actor,
    ) -> Result<CatalogItemId, SubmissionError> {
        let mut sub = self.require_admin_submission(id, actor).await?;
        sub.set_status(SubmissionStatus::Published)
            .map_err(|e| SubmissionError::invalid("invalid_state", e))?;
        let identity = sub.identity.clone().ok_or_else(|| {
            SubmissionError::invalid("missing_identity", "submission has no identity")
        })?;

        // 组装目录项：名称/描述优先取服务端验证过的字段（manifest / GitHub
        // 元数据），用户输入只是待审核建议（§8.3）。
        let meta = &sub.github_meta;
        let name = sub
            .install_hint
            .as_ref()
            .and_then(|h| h.package_name.clone())
            .or_else(|| {
                meta.as_ref()
                    .map(|m| m.full_name.rsplit('/').next().unwrap_or("").to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| sub.name.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| identity.project_key().to_string());
        // 纵深防御：发布路径对文本做最终清洗（§12.2 不保存未经处理的 HTML）。
        let name = sanitize_text(&name, crate::application::aggregation_service::MAX_NAME_LEN);
        let description = sanitize_text(
            &meta
                .as_ref()
                .and_then(|m| m.description.clone())
                .or_else(|| sub.description.clone())
                .unwrap_or_default(),
            crate::application::aggregation_service::MAX_DESCRIPTION_LEN,
        );
        let author = Author {
            name: identity.owner_key().to_string(),
        };

        let mut item = CatalogItem::from_identity(identity);
        item.name = name;
        item.description = description;
        item.author = author;
        item.categories = sub.categories.clone();
        item.install = sub.install_hint.clone().unwrap_or_else(InstallHint::manual);
        item.license = meta.as_ref().and_then(|m| m.license.clone());
        item.default_branch = meta.as_ref().and_then(|m| m.default_branch.clone());
        item.repository_updated_at = meta.as_ref().and_then(|m| m.updated_at);
        item.source_ids = vec![sub.target_source_id.clone()];
        // provenance：投稿发布也保留来源与时间（§5.3 不可省略）。
        item.provenance.push(ProvenanceEntry {
            source_id: sub.target_source_id.clone(),
            revision: format!("submission:{}", sub.id),
            synced_at: sub.updated_at,
            field_sources: std::collections::HashMap::new(),
        });
        item.status = CatalogItemStatus::Published;
        item.catalog_version = CatalogVersion::new("pending");
        item.indexed_at = self.clock.now();

        self.repo
            .upsert_published_item(&item)
            .await
            .map_err(|e| match e {
                // 安全复核：人工下架/拒绝项不可重新发布 → 409。
                RepositoryError::Conflict(msg) => SubmissionError::invalid("hidden_item", msg),
                other => Self::internal(other),
            })?;
        sub.updated_at = self.clock.now();
        self.repo
            .update_submission(&sub)
            .await
            .map_err(Self::internal)?;
        self.metrics.submission_event("published");
        self.audit(
            actor,
            "submission_published",
            sub.id.as_str(),
            serde_json::json!({ "catalog_item_id": item.id.as_str() }),
        )
        .await;
        Ok(item.id)
    }

    async fn hide(&self, id: &CatalogItemId, actor: &Actor) -> Result<(), SubmissionError> {
        if actor.role != ActorRole::Admin {
            return Err(SubmissionError::Forbidden);
        }
        self.repo
            .set_item_status(id, CatalogItemStatus::Hidden)
            .await
            .map_err(Self::internal)?;
        self.audit(actor, "item_hidden", id.as_str(), serde_json::json!({}))
            .await;
        Ok(())
    }

    async fn unhide(&self, id: &CatalogItemId, actor: &Actor) -> Result<(), SubmissionError> {
        if actor.role != ActorRole::Admin {
            return Err(SubmissionError::Forbidden);
        }
        self.repo
            .set_item_status(id, CatalogItemStatus::Published)
            .await
            .map_err(Self::internal)?;
        self.audit(actor, "item_unhidden", id.as_str(), serde_json::json!({}))
            .await;
        Ok(())
    }
}

impl SubmissionService {
    async fn require_admin_submission(
        &self,
        id: &SubmissionId,
        actor: &Actor,
    ) -> Result<Submission, SubmissionError> {
        if actor.role != ActorRole::Admin {
            return Err(SubmissionError::Forbidden);
        }
        self.repo
            .get_submission(id)
            .await
            .map_err(Self::internal)?
            .ok_or(SubmissionError::NotFound)
    }
}
