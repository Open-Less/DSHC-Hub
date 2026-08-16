//! 插件唯一性（§5.2）：GitHub 用户名 + 项目名称 + 项目链接的规范化三元组。
//!
//! - `owner_key` / `project_key`：Unicode case-fold + NFC 归一化；
//! - `repository_url`：规范化 HTTPS GitHub URL；
//! - `identity_key`：SHA-256(owner_key "\0" project_key "\0" repository_url)。
//!
//! 数据库必须对三元组本身建立唯一约束（见 migrations/0001_init.sql），
//! 不能只依赖哈希概率。

use std::fmt;
use std::str::FromStr;

use caseless::default_case_fold_str;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::error::UrlError;

pub const GITHUB_HOST: &str = "github.com";
pub const MAX_OWNER_LEN: usize = 39;
pub const MAX_REPO_LEN: usize = 100;

/// 规范化后的 HTTPS GitHub 仓库 URL（§5.2 的 URL 规范化规则）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CanonicalGithubUrl {
    url: String,
    owner: String,
    repo: String,
}

impl CanonicalGithubUrl {
    pub fn parse(input: &str) -> Result<Self, UrlError> {
        let trimmed = input.trim();
        // 原始输入中的控制字符直接拒绝（url 库会把它 percent-encode 掉）。
        if trimmed.chars().any(|c| c.is_control()) {
            return Err(UrlError::ControlCharacters);
        }
        let mut u = Url::parse(trimmed).map_err(|_| UrlError::RelativeUrl)?;

        if u.scheme() != "https" {
            return Err(UrlError::InvalidScheme);
        }
        if !u.username().is_empty() || u.password().is_some() {
            return Err(UrlError::HasUserInfo);
        }
        if u.port().is_some() {
            return Err(UrlError::InvalidPort);
        }
        let host = u.host_str().ok_or(UrlError::NotGithub)?.to_lowercase();
        let host = host.strip_prefix("www.").unwrap_or(&host);
        if host != GITHUB_HOST {
            return Err(UrlError::NotGithub);
        }

        // 移除 query、fragment 和末尾 `/`（§5.2）。
        u.set_query(None);
        u.set_fragment(None);

        let mut path = u.path().to_string();
        while path.ends_with('/') {
            path.pop();
        }
        if !path.starts_with('/') || path.len() <= 1 {
            return Err(UrlError::InvalidPath);
        }

        let mut segs = path[1..].split('/');
        let owner = segs.next().ok_or(UrlError::InvalidPath)?;
        let mut repo = segs.next().ok_or(UrlError::InvalidPath)?;
        if segs.next().is_some() || owner.is_empty() || repo.is_empty() {
            return Err(UrlError::InvalidPath);
        }
        if owner == "." || owner == ".." || repo == "." || repo == ".." {
            return Err(UrlError::InvalidPath);
        }

        // 移除仓库末尾 `.git`（不区分大小写）。
        if repo.to_lowercase().ends_with(".git") {
            repo = &repo[..repo.len() - 4];
            if repo.is_empty() {
                return Err(UrlError::EmptyRepo);
            }
        }

        // 段做 percent-decode 后再查控制字符/空白（防 %0A、%20 绕过）。
        let owner_decoded = percent_decode_segment(owner);
        let repo_decoded = percent_decode_segment(repo);
        if contains_forbidden(&owner_decoded) || contains_forbidden(&repo_decoded) {
            return Err(UrlError::ControlCharacters);
        }
        if owner_decoded.len() > MAX_OWNER_LEN || repo_decoded.len() > MAX_REPO_LEN {
            return Err(UrlError::TooLong);
        }
        // 解码后的段不得引入路径结构字符（防 %2F、%23、%3F、%5C 绕过段数/
        // 结构校验造成身份混淆，安全审查 M2）。
        if contains_path_structure(&owner_decoded) || contains_path_structure(&repo_decoded) {
            return Err(UrlError::InvalidPath);
        }
        // 规范化后的 URL 用解码后的段重建（避免 %20 等残留）。
        let owner = owner_decoded;
        let repo = repo_decoded;

        Ok(CanonicalGithubUrl {
            url: format!("https://{GITHUB_HOST}/{owner}/{repo}"),
            owner: owner.to_string(),
            repo: repo.to_string(),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.url
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }
}

impl fmt::Display for CanonicalGithubUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.url)
    }
}

impl FromStr for CanonicalGithubUrl {
    type Err = UrlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        CanonicalGithubUrl::parse(s)
    }
}

fn contains_forbidden(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// 解码后段中禁止出现的路径结构字符（§5.2：owner/repo 必须是单段）。
fn contains_path_structure(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '/' | '#' | '?' | '\\' | '%'))
}

/// percent-decode URL 路径段（用于校验与重建）。
fn percent_decode_segment(s: &str) -> String {
    use std::borrow::Cow;
    let decoded = percent_encoding::percent_decode_str(s).decode_utf8_lossy();
    match decoded {
        Cow::Borrowed(b) => b.to_string(),
        Cow::Owned(o) => o,
    }
}

/// Unicode case-fold（先 NFC 再 case-fold，§5.2）。
pub fn case_fold(s: &str) -> String {
    let nfc: String = s.nfc().collect();
    default_case_fold_str(&nfc)
}

/// 规范化三元组身份。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PluginIdentity {
    owner_key: String,
    project_key: String,
    repository_url: CanonicalGithubUrl,
    identity_key: String,
}

impl PluginIdentity {
    pub fn from_github(owner: &str, repo: &str, repository_url: CanonicalGithubUrl) -> Self {
        let owner_key = case_fold(owner);
        let project_key = case_fold(repo);
        // GitHub 用户名/仓库名大小写不敏感：URL 也 case-fold 后再入哈希，
        // 保证同一仓库不同大小写写法能稳定去重（§5.2）。
        let url_key = case_fold(repository_url.as_str());
        let mut h = Sha256::new();
        h.update(owner_key.as_bytes());
        h.update(b"\0");
        h.update(project_key.as_bytes());
        h.update(b"\0");
        h.update(url_key.as_bytes());
        let identity_key = hex::encode(h.finalize());
        PluginIdentity {
            owner_key,
            project_key,
            repository_url,
            identity_key,
        }
    }

    pub fn owner_key(&self) -> &str {
        &self.owner_key
    }

    pub fn project_key(&self) -> &str {
        &self.project_key
    }

    pub fn repository_url(&self) -> &CanonicalGithubUrl {
        &self.repository_url
    }

    pub fn identity_key(&self) -> &str {
        &self.identity_key
    }
}

impl fmt::Display for PluginIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.identity_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<CanonicalGithubUrl, UrlError> {
        CanonicalGithubUrl::parse(s)
    }

    #[test]
    fn normalizes_case_git_trailing_slash_query_fragment() {
        let u = parse("HTTPS://WWW.GitHub.com/Example/My-Plugin.git/?utm_source=x#readme").unwrap();
        assert_eq!(u.as_str(), "https://github.com/Example/My-Plugin");
        assert_eq!(u.owner(), "Example");
        assert_eq!(u.repo(), "My-Plugin");
    }

    #[test]
    fn accepts_plain_https_url() {
        let u = parse("https://github.com/example/plugin").unwrap();
        assert_eq!(u.as_str(), "https://github.com/example/plugin");
    }

    #[test]
    fn rejects_non_https() {
        assert_eq!(parse("http://github.com/a/b"), Err(UrlError::InvalidScheme));
        assert_eq!(parse("ftp://github.com/a/b"), Err(UrlError::InvalidScheme));
    }

    #[test]
    fn rejects_non_github_hosts() {
        assert_eq!(parse("https://gitlab.com/a/b"), Err(UrlError::NotGithub));
        assert_eq!(
            parse("https://github.com.evil.org/a/b"),
            Err(UrlError::NotGithub)
        );
        assert_eq!(parse("https://example.org"), Err(UrlError::NotGithub));
    }

    #[test]
    fn rejects_extra_path_segments() {
        assert_eq!(
            parse("https://github.com/a/b/c"),
            Err(UrlError::InvalidPath)
        );
        assert_eq!(parse("https://github.com/a"), Err(UrlError::InvalidPath));
    }

    #[test]
    fn rejects_empty_owner_repo() {
        assert_eq!(parse("https://github.com//b"), Err(UrlError::InvalidPath));
        assert_eq!(parse("https://github.com/a/"), Err(UrlError::InvalidPath));
        assert_eq!(parse("https://github.com/"), Err(UrlError::InvalidPath));
        assert_eq!(parse("https://github.com/a/.git"), Err(UrlError::EmptyRepo));
    }

    #[test]
    fn rejects_dot_segments_and_credentials_and_port() {
        assert_eq!(parse("https://github.com/../b"), Err(UrlError::InvalidPath));
        assert_eq!(
            parse("https://user:pass@github.com/a/b"),
            Err(UrlError::HasUserInfo)
        );
        assert_eq!(
            parse("https://github.com:8443/a/b"),
            Err(UrlError::InvalidPort)
        );
    }

    #[test]
    fn rejects_control_and_space_characters() {
        assert_eq!(
            parse("https://github.com/a/b\nc"),
            Err(UrlError::ControlCharacters)
        );
        assert_eq!(
            parse("https://github.com/a/b c"),
            Err(UrlError::ControlCharacters)
        );
        assert_eq!(
            parse("https://github.com/a\u{0000}/b"),
            Err(UrlError::ControlCharacters)
        );
    }

    #[test]
    fn rejects_relative() {
        assert_eq!(parse("github.com/a/b"), Err(UrlError::RelativeUrl));
        assert_eq!(parse(""), Err(UrlError::RelativeUrl));
    }

    #[test]
    fn rejects_percent_encoded_path_structure() {
        // %2F 解码为 / → 必须拒绝（否则三段 URL 绕过段数校验）。
        assert_eq!(
            parse("https://github.com/a%2Fb/c"),
            Err(UrlError::InvalidPath)
        );
        // %23 解码为 # → 拒绝（否则 canonical URL 变成 fragment，身份混淆）。
        assert_eq!(
            parse("https://github.com/a/b%23x"),
            Err(UrlError::InvalidPath)
        );
        assert_eq!(
            parse("https://github.com/a%3Fb/c"),
            Err(UrlError::InvalidPath)
        );
        assert_eq!(
            parse("https://github.com/a/b%5C"),
            Err(UrlError::InvalidPath)
        );
        // 普通字符的 percent-encoding 仍然允许（如 %20 已在 ControlCharacters 拒绝）。
        assert!(parse("https://github.com/a/b%2Dx").is_ok());
    }

    #[test]
    fn rejects_too_long_names() {
        let long_owner = "a".repeat(MAX_OWNER_LEN + 1);
        assert_eq!(
            parse(&format!("https://github.com/{long_owner}/b")),
            Err(UrlError::TooLong)
        );
        let long_repo = "b".repeat(MAX_REPO_LEN + 1);
        assert_eq!(
            parse(&format!("https://github.com/a/{long_repo}")),
            Err(UrlError::TooLong)
        );
    }

    #[test]
    fn identity_stable_and_distinguishes_triples() {
        let url = |s: &str| CanonicalGithubUrl::parse(s).unwrap();
        let a1 = PluginIdentity::from_github(
            "Example",
            "Plugin",
            url("https://github.com/example/plugin"),
        );
        let a2 = PluginIdentity::from_github(
            "example",
            "Plugin",
            url("https://github.com/EXAMPLE/Plugin"),
        );
        assert_eq!(a1.identity_key(), a2.identity_key());

        // 同名不同链接 → 不同 identity。
        let b = PluginIdentity::from_github(
            "Example",
            "Plugin",
            url("https://github.com/example/plugin-2"),
        );
        assert_ne!(a1.identity_key(), b.identity_key());

        // 同链接不同项目名 → 不同 identity（§5.2：不得静默合并）。
        let c = PluginIdentity::from_github(
            "Example",
            "OtherName",
            url("https://github.com/example/plugin"),
        );
        assert_ne!(a1.identity_key(), c.identity_key());
    }

    #[test]
    fn case_fold_handles_unicode() {
        // GitHub 用户名本身限制为 ASCII，但 case-fold 逻辑需对 Unicode 安全。
        assert_eq!(case_fold("STRASSE"), "strasse");
        assert_eq!(case_fold("İ"), default_case_fold_str("İ"));
        let folded = case_fold("Ä");
        assert!(folded.eq_ignore_ascii_case("ä") || folded == "a\u{308}");
    }
}
