//! GitHub 网关 seam：投稿验证只依赖该接口，测试注入 fake（§9.1）。

use crate::domain::submission::GithubMeta;
use crate::error::GithubError;

#[async_trait::async_trait]
pub trait GithubGateway: Send + Sync {
    /// 拉取公开仓库元数据（校验 canonical redirect、license、archived 等）。
    async fn repo_metadata(&self, owner: &str, repo: &str) -> Result<GithubMeta, GithubError>;

    /// 拉取仓库默认分支下的原始文件；404 返回 Ok(None)。
    async fn raw_file(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, GithubError>;
}

/// 从 `package.json` 字节解析插件名（D5：安装字段必须由 manifest parser 生成）。
pub fn parse_package_name(bytes: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let name = value.get("name")?.as_str()?.trim();
    if name.is_empty() || name.len() > 200 {
        return None;
    }
    if name
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '<' || c == '>')
    {
        return None;
    }
    Some(name.to_string())
}
