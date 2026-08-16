//! 投稿流程对象（§9）：状态机
//! received → validated → awaiting_review → accepted → published
//!                             ↘ rejected / needs_changes → received

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::catalog::{CatalogItemId, SourceId};
use super::identity::PluginIdentity;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubmissionId(String);

impl SubmissionId {
    pub fn new(id: impl Into<String>) -> Self {
        SubmissionId(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn generate() -> Self {
        SubmissionId(format!("sub_{}", uuid::Uuid::new_v4().simple()))
    }
}

impl std::fmt::Display for SubmissionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 投稿状态（§9.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionStatus {
    Received,
    Validated,
    AwaitingReview,
    Accepted,
    Published,
    Rejected,
    NeedsChanges,
}

impl SubmissionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SubmissionStatus::Received => "received",
            SubmissionStatus::Validated => "validated",
            SubmissionStatus::AwaitingReview => "awaiting_review",
            SubmissionStatus::Accepted => "accepted",
            SubmissionStatus::Published => "published",
            SubmissionStatus::Rejected => "rejected",
            SubmissionStatus::NeedsChanges => "needs_changes",
        }
    }

    /// §9.1 状态机是否允许从当前状态迁移到 target。
    pub fn can_transition(&self, target: SubmissionStatus) -> bool {
        matches!(
            (self, target),
            (SubmissionStatus::Received, SubmissionStatus::Validated)
                | (SubmissionStatus::Received, SubmissionStatus::NeedsChanges)
                | (SubmissionStatus::Received, SubmissionStatus::Rejected)
                | (
                    SubmissionStatus::Validated,
                    SubmissionStatus::AwaitingReview
                )
                | (SubmissionStatus::AwaitingReview, SubmissionStatus::Accepted)
                | (SubmissionStatus::AwaitingReview, SubmissionStatus::Rejected)
                | (
                    SubmissionStatus::AwaitingReview,
                    SubmissionStatus::NeedsChanges
                )
                | (SubmissionStatus::Accepted, SubmissionStatus::Published)
                | (SubmissionStatus::NeedsChanges, SubmissionStatus::Received)
        )
    }
}

/// 验证诊断（§7.1 / §9.1）。severity: "error" | "warning"。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub severity: String,
}

impl Diagnostic {
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Diagnostic {
            code: code.into(),
            message: message.into(),
            field: None,
            severity: "error".to_string(),
        }
    }

    pub fn warning(code: impl Into<String>, message: impl Into<String>) -> Self {
        Diagnostic {
            code: code.into(),
            message: message.into(),
            field: None,
            severity: "warning".to_string(),
        }
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }
}

/// GitHub 仓库公开元数据（来自 GitHub adapter，§9.1 验证）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubMeta {
    pub full_name: String,
    pub default_branch: Option<String>,
    pub license: Option<String>,
    pub archived: bool,
    pub description: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub html_url: String,
}

/// 投稿（§8.3）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Submission {
    pub id: SubmissionId,
    pub actor_id: String,
    /// 用户原始提交值（仅展示，不做唯一性判断，§5.2）。
    pub repository_url: String,
    pub identity: Option<PluginIdentity>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub categories: Vec<String>,
    pub target_source_id: SourceId,
    pub status: SubmissionStatus,
    pub github_meta: Option<GithubMeta>,
    pub install_hint: Option<crate::domain::catalog::InstallHint>,
    pub diagnostics: Vec<Diagnostic>,
    pub idempotency_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Submission {
    pub fn new(
        id: SubmissionId,
        actor_id: String,
        repository_url: String,
        identity: PluginIdentity,
        target_source_id: SourceId,
        now: DateTime<Utc>,
        idempotency_key: Option<String>,
    ) -> Self {
        Submission {
            id,
            actor_id,
            repository_url,
            identity: Some(identity),
            name: None,
            description: None,
            categories: vec![crate::domain::category::FALLBACK_CATEGORY_ID.to_string()],
            target_source_id,
            status: SubmissionStatus::Received,
            github_meta: None,
            install_hint: None,
            diagnostics: vec![],
            idempotency_key,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn transitions(&self, target: SubmissionStatus) -> Result<(), String> {
        if self.status.can_transition(target) {
            Ok(())
        } else {
            Err(format!(
                "illegal submission transition {} -> {}",
                self.status.as_str(),
                target.as_str()
            ))
        }
    }

    pub fn set_status(&mut self, target: SubmissionStatus) -> Result<(), String> {
        self.transitions(target)?;
        self.status = target;
        Ok(())
    }
}

/// 用户提交命令（§8.3 请求体）。
#[derive(Debug, Clone, Deserialize)]
pub struct SubmitPlugin {
    pub repository_url: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub target_source_id: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// 操作者（§12.3 管理操作角色检查）。
#[derive(Debug, Clone)]
pub struct Actor {
    pub id: String,
    pub role: ActorRole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorRole {
    User,
    Admin,
}

/// 审计事件（§9.1：审核动作写入 audit log）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: String,
    pub actor: String,
    pub action: String,
    pub target: String,
    #[serde(default)]
    pub detail: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

impl AuditEvent {
    pub fn new(
        actor: &str,
        action: &str,
        target: &str,
        detail: serde_json::Value,
        now: DateTime<Utc>,
    ) -> Self {
        AuditEvent {
            id: format!("aev_{}", uuid::Uuid::new_v4().simple()),
            actor: actor.to_string(),
            action: action.to_string(),
            target: target.to_string(),
            detail,
            created_at: now,
        }
    }
}

/// 提交流程中引用的目录项（发布后）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedItemRef {
    pub item_id: CatalogItemId,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legal_transitions() {
        assert!(SubmissionStatus::Received.can_transition(SubmissionStatus::Validated));
        assert!(SubmissionStatus::Validated.can_transition(SubmissionStatus::AwaitingReview));
        assert!(SubmissionStatus::AwaitingReview.can_transition(SubmissionStatus::Accepted));
        assert!(SubmissionStatus::Accepted.can_transition(SubmissionStatus::Published));
        assert!(SubmissionStatus::NeedsChanges.can_transition(SubmissionStatus::Received));
        assert!(SubmissionStatus::Received.can_transition(SubmissionStatus::Rejected));
    }

    #[test]
    fn review_cannot_be_skipped() {
        // §14.3：submission 状态机不可跳过审核。
        assert!(!SubmissionStatus::Received.can_transition(SubmissionStatus::Published));
        assert!(!SubmissionStatus::Validated.can_transition(SubmissionStatus::Published));
        assert!(!SubmissionStatus::Received.can_transition(SubmissionStatus::Accepted));
        // 已拒绝为终态。
        assert!(!SubmissionStatus::Rejected.can_transition(SubmissionStatus::Accepted));
        assert!(!SubmissionStatus::Rejected.can_transition(SubmissionStatus::Published));
        assert!(!SubmissionStatus::Rejected.can_transition(SubmissionStatus::Received));
    }
}
