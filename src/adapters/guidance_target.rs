//! 第三方 source 转交引导 adapter（§9.2 / D7）。渲染逻辑位于
//! `application::submission_service::render_guidance`（应用层不反向依赖 adapter）；
//! 本模块保留文档 §10 的工程结构，并提供测试。

pub use crate::application::submission_service::{GuidancePayload, GuidanceSpec};

/// 渲染转交模板（re-export，见 application::submission_service）。
pub use crate::application::submission_service::render_guidance;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::catalog::SourceId;
    use crate::domain::identity::{CanonicalGithubUrl, PluginIdentity};
    use crate::domain::submission::{Submission, SubmissionId, SubmissionStatus};
    use chrono::Utc;

    #[test]
    fn renders_template_placeholders() {
        let spec = GuidanceSpec {
            source_id: SourceId::new("community-example"),
            display_name: "Example Community".into(),
            url: "https://example.org/contribute".into(),
            template_kind: "markdown".into(),
            template: Some("Name: {{name}}\nRepo: {{repository_url}}".into()),
        };
        let url = CanonicalGithubUrl::parse("https://github.com/a/b").unwrap();
        let identity = PluginIdentity::from_github("a", "b", url);
        let sub = Submission {
            id: SubmissionId::generate(),
            actor_id: "user".into(),
            repository_url: "https://github.com/a/b".into(),
            identity: Some(identity),
            name: Some("Nice Plugin".into()),
            description: Some("desc".into()),
            categories: vec!["agent".into()],
            target_source_id: SourceId::new("community-example"),
            status: SubmissionStatus::AwaitingReview,
            github_meta: None,
            install_hint: None,
            diagnostics: vec![],
            idempotency_key: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let payload = render_guidance(&spec, &sub);
        assert_eq!(
            payload.content,
            "Name: Nice Plugin\nRepo: https://github.com/a/b"
        );
        assert_eq!(payload.target_url, "https://example.org/contribute");
    }
}
