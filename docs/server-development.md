---
id: dshc-hub.server-development
title: DSHC-Hub 服务端 Rust 开发文档
summary: 多源插件市场的领域模型、聚合流水线、Rust 模块接口、HTTP 接口、提交审核和生产运维约束。
kind: architecture
status: draft
content_stage: design
source_issue: https://github.com/Code-DSH/deepseek-harness-code/issues/1
last_updated: 2026-08-17
---

# DSHC-Hub 服务端 Rust 开发文档

## 1. 文档目的

本文档用于指导 DSHC-Hub 独立仓库的 Rust 服务端开发。DSHC-Hub 是 DSHC 的聚合插件市场后端：它接入多个外部 source，校验、归一化、去重、分类并分发插件元数据；它不托管插件源码、不执行插件代码，也不替代 GitHub。

本文档针对以下开发角色：

- Rust 服务端开发者：实现领域模块、source adapter、聚合任务和 HTTP 接口；
- 运维开发者：部署数据库、同步任务、日志、指标和备份；
- DSHC 应用端开发者：依据稳定的 `/api/v1` 契约实现市场页面；
- source 维护者：按照 source contract 提供插件元数据。

本文档是设计草案。D1-D7 已冻结（见第 3 节）；后续新增的产品或运营决策必须先确认，再固化为用户可见行为。

## 2. 已确认的产品边界

这些内容来自 issue #1，视为本项目的需求基线：

1. 市场由多个 source 组成，市场只负责聚合、处理、整理和分发。
2. 插件的业务唯一性由 GitHub 用户名、项目名称、项目链接三元组决定。
3. 服务端使用 Rust 编写。
4. 插件展示层指向 GitHub 项目；DSHC-Hub 不把插件源码作为自己的下载资产。
5. 插件条目至少包含名称、描述、作者、分类、版本、GitHub 链接和 source 标识。
6. DSHC 需要能够查询市场、按分类浏览、查看详情并引导用户下载或安装。
7. 用户可以提交 GitHub 仓库到官方 source，并且系统需要支持引导用户提交到第三方 source。

除上述 issue 基线外，D1-D7 产品决策已于 2026-08-17 冻结，见第 3 节。其中 D5 自动安装不改变“服务端不执行插件代码”的边界：执行发生在 DSHC 客户端，服务端只提供经过校验的结构化安装规格。

### 2.1 明确的非目标

- 不在 DSHC-Hub 中保存或执行任意插件代码。
- 不在服务端替用户运行 `dsh plugin`、npm、pnpm 或 GitHub Actions。
- 不把 GitHub 仓库镜像为 DSHC-Hub 的源码仓库。
- 不因为单个 source 暂时不可用而清空整个市场。
- 不把 source 提供的任意字段未经校验地直接拼进 HTML、命令或 shell 参数。

## 3. 已确认的产品决策（冻结）

以下决策已于 2026-08-17 冻结。服务端实现按冻结结论推进；任何变更需要重新评审，并在第 18 节追加记录。

| 编号 | 决策 | 冻结结论 | 影响 |
| --- | --- | --- | --- |
| D1 | 产品和仓库的正式名称 | 以 `DSHC` / `DSHC-Hub` 为正式名称，保留 `DHC` / `DHC-Hub` 别名映射兼容旧引用 | README、域名、包名、接口文档和 UI 文案 |
| D2 | 市场页面形态 | 优先 DSHC 内嵌官方页面；保留设置入口打开 Hub 完整 Web 页面的兜底 | 服务端同时支持内嵌（CORS allowlist）和完整 Web 页面两种消费方式；最终页面形态由客户端确认 |
| D3 | 官方 source 投稿 | GitHub OAuth 登录 + 人工审核后发布 | 身份、反滥用、数据库和运营后台 |
| D4 | Source 接入协议 | 统一 HTTPS JSON feed，source 通过服务端配置注册 | adapter 数量、同步任务和 source 维护成本 |
| D5 | 安装策略 | 自动安装：服务端只返回结构化安装规格，DSHC 客户端在用户明确确认后构造并执行官方 `dsh plugin` 命令；服务端不返回可执行命令字符串 | 结构化 InstallHint、安装规格校验、客户端确认流程和安全审计 |
| D6 | 持久化和部署形态 | PostgreSQL + Rust API + 外部定时 sync worker | 迁移、备份、审核队列和部署成本 |
| D7 | 第三方 source 转交 | 第一版只提供提交模板/链接转交，不自动转交、不保存第三方凭据 | 避免第一版接入多个写入 API，后续可增量添加 adapter |

冻结说明：D5 只冻结“由客户端自动安装”的方向；安装按钮的交互文案、确认流程和权限展示属于客户端决策，不在本仓库拍板。

## 4. 总体架构

DSHC-Hub 采用“深模块 + 适配器”的结构。外部调用者只依赖少量稳定接口；source 差异、GitHub 校验、去重、缓存和数据库细节隐藏在实现内部。

```text
                  ┌──────────────────────────────┐
                  │  DSHC / Web / 管理工具        │
                  └──────────────┬───────────────┘
                                 │ HTTPS /api/v1
                  ┌──────────────▼───────────────┐
                  │ HTTP Module                   │
                  │ auth / rate limit / DTO       │
                  └──────────────┬───────────────┘
                                 │ application interface
                  ┌──────────────▼───────────────┐
                  │ Catalog Module                │
                  │ query / detail / submit       │
                  └───────┬──────────────┬────────┘
                          │              │
              ┌───────────▼──────┐ ┌────▼───────────┐
              │ Aggregation       │ │ Submission     │
              │ normalize/dedupe  │ │ review/forward │
              └───────────┬──────┘ └────┬───────────┘
                          │              │
              ┌───────────▼──────────────▼──────────┐
              │ Adapter seams                         │
              │ SourceReader / SourceWriter / GitHub │
              │ CatalogRepository / Clock             │
              └───────────┬──────────────┬──────────┘
                          │              │
                  ┌───────▼──────┐ ┌────▼──────────┐
                  │ HTTP JSON     │ │ PostgreSQL /  │
                  │ source adapter│ │ test memory   │
                  └───────────────┘ └───────────────┘
```

### 4.1 进程和任务形态

建议第一版使用一个二进制、两个明确命令：

```text
dshc-hub serve       # HTTP API
dshc-hub sync        # 执行一次或指定 source 的同步
```

同步由外部 scheduler（cron、GitHub Actions、平台定时任务或容器任务）触发。第一版不在 API 进程中内置不可观测的长期后台线程；这样可以让同步失败、重试和发布都具有明确的任务记录。后续确有需要时可添加 `worker` 命令，而不改变领域接口。

### 4.2 数据流

```text
source fetch
  → 解码与 schema 校验
  → GitHub URL 归一化
  → 元数据校验
  → identity 计算
  → source 内去重
  → 跨 source 合并
  → category 映射
  → 排序字段计算
  → 事务写入新 snapshot
  → 原子发布 catalog version
  → API 查询
```

任何阶段失败都必须保留上一次成功的 source snapshot。除非管理员明确执行下架，单次同步失败不能让用户看到空市场。

## 5. 领域模型

### 5.1 术语

| 术语 | 含义 |
| --- | --- |
| Source | 提供插件元数据的外部来源；可读 source 和可写 submission target 分开建模 |
| Source snapshot | 某个 source 在某次成功同步时提供的完整、可复现输入 |
| Catalog item | 聚合后向 DSHC 分发的插件条目 |
| Provenance | 条目来自哪些 source、对应哪个 source revision 以及何时同步 |
| Plugin identity | GitHub 用户名 + 项目名称 + 项目链接的规范化三元组 |
| Submission | 用户提交一个 GitHub 仓库等待校验、审核和发布的流程对象 |
| Catalog version | 一次成功发布的全局目录版本，用于缓存和增量刷新 |

### 5.2 插件唯一性

原始需求规定三元组作为唯一标识。服务端应同时保存可读字段和不可变身份键：

```text
owner_key       = Unicode case-fold 后的 GitHub 用户名
project_key     = Unicode case-fold 后的 GitHub 项目名
repository_url  = 规范化后的 HTTPS GitHub URL

identity_key    = SHA-256(owner_key + "\0" + project_key + "\0" + case_fold(repository_url))
```

实现说明（D8 冻结，见第 18 节）：`repository_url` 入哈希前先做与
owner/project 相同的 case-fold——GitHub 用户名/仓库名大小写不敏感，
同一仓库不同大小写写法必须稳定去重；存储的 `repository_url` 保留
原始大小写用于展示，身份键与公开 ID 基于 case-fold 后的 URL。

`identity_key` 只是索引和公开 ID 的方便表示，数据库必须对三元组本身建立唯一约束，不能只依赖哈希概率。

URL 规范化规则：

- 只接受 `https://github.com/<owner>/<repo>`；第一版不接受任意 GitHub Enterprise 地址，除非 D1/D4 另行确认；
- host 转小写，移除 `www.`；
- 移除 query、fragment 和末尾 `/`；
- 移除仓库末尾 `.git`；
- owner 和 repo 必须非空，不能含控制字符；
- 不跟随用户给出的任意重定向来改变身份；GitHub canonical redirect 由 GitHub adapter 单独校验；
- 展示用 `display_url` 可以保留原始提交值，但不能用于唯一性和跳转安全判断。

如果同一个 GitHub 仓库在不同 source 中使用不同项目名称，按 issue 的三元组规则视为两个候选 identity；聚合器可以生成冲突告警，但不得静默合并。

### 5.3 Catalog item 建议结构

```rust
pub struct CatalogItem {
    pub id: CatalogItemId,
    pub identity: PluginIdentity,
    pub name: String,
    pub description: String,
    pub author: Author,
    pub categories: Vec<CategoryId>,
    pub version: Option<VersionValue>,
    pub repository_url: CanonicalGithubUrl,
    pub source_ids: Vec<SourceId>,
    pub provenance: Vec<ProvenanceEntry>,
    pub install: InstallHint,
    pub license: Option<String>,
    pub repository_updated_at: Option<DateTime<Utc>>,
    pub indexed_at: DateTime<Utc>,
    pub catalog_version: CatalogVersion,
    pub status: CatalogItemStatus,
}
```

字段约束：

- `name`、`description`、作者展示名、分类名均为纯文本，不允许服务端保存未经处理的 HTML；
- `description` 在 API 中返回纯文本或受限 Markdown，页面端不得把它当作任意 HTML；
- `version` 允许缺失，因为 GitHub 项目未必发布符合 SemVer 的版本；原始版本字符串应另存为 `raw_version`；
- `install` 只描述安装提示和 manifest 信息，不包含可直接执行的 shell 字符串；
- `source_ids` 与 `provenance` 不能省略，否则无法解释去重和审核来源；
- `status` 至少包含 `published`、`hidden`、`rejected`，内部候选项可以使用 `pending`。

建议的 `InstallHint`：

```rust
pub struct InstallHint {
    pub package_name: Option<String>,
    pub manifest_path: Option<String>,
    pub install_mode: InstallMode,
    pub verified_at: Option<DateTime<Utc>>,
    pub instructions_url: Option<CanonicalHttpsUrl>,
}
```

```rust
pub enum InstallMode { Auto, Manual }
```

D5 已冻结为自动安装：安装字段必须由 manifest parser 生成，只返回结构化 package spec（包名、manifest 路径、安装模式、校验时间），不返回可执行命令字符串；`dsh plugin` 命令由客户端依据结构化字段构造。`install_mode` 标记条目是否可自动安装（`auto`）或仅支持手动引导（`manual`）。不得接受 source 直接提供的命令，也不得返回含换行、引号或 shell 控制符的字符串。

### 5.4 分类体系

分类由 DSHC-Hub 维护 canonical taxonomy，source 的自定义分类通过映射表转换。推荐初始 ID：

```text
agent
developer-tools
workflow
ui
productivity
integration
knowledge
security
other
```

分类对象包含 `id`、双语显示名、排序号和启用状态。条目可以有多个分类，但至少有一个 `other` 回退分类。分类 ID 是 API 稳定值，显示名可以随本地化调整。

### 5.5 Source 元数据

```rust
pub struct SourceDescriptor {
    pub id: SourceId,
    pub display_name: String,
    pub kind: SourceKind,
    pub endpoint: CanonicalHttpsUrl,
    pub priority: i32,
    pub enabled: bool,
    pub capabilities: SourceCapabilities,
    pub last_successful_sync: Option<DateTime<Utc>>,
    pub last_error: Option<PublicSourceError>,
}
```

source 的 endpoint、token、管理凭据必须存配置或 secret store，不能写入面向 DSHC 的公开响应。

## 6. Source contract

### 6.1 读写接口分离

不要定义一个同时承担拉取、提交、审核和转交的胖 `Source` 接口。至少拆为以下两个 seam：

```rust
#[async_trait]
pub trait SourceReader: Send + Sync {
    fn descriptor(&self) -> &SourceDescriptor;
    async fn fetch_snapshot(&self, request: FetchRequest)
        -> Result<SourceSnapshot, SourceReadError>;
}

#[async_trait]
pub trait SubmissionTarget: Send + Sync {
    fn descriptor(&self) -> &SourceDescriptor;
    async fn submit(&self, request: SubmissionRequest)
        -> Result<SubmissionReceipt, SubmissionWriteError>;
}
```

这是服务端的主要 seam：HTTP JSON、GitHub repository、官方数据库 source 和测试 fake 都可以分别作为 adapter。调用方不需要知道 HTTP headers、GitHub API pagination 或数据库表结构。

### 6.2 第一版 JSON feed

D4 已冻结为 HTTPS JSON feed，source 只需发布：

```json
{
  "schema_version": 1,
  "source": {
    "id": "community-example",
    "name": "Example Community"
  },
  "revision": "2026-08-17T00:00:00Z",
  "plugins": [
    {
      "name": "Example Plugin",
      "description": "Plain text description.",
      "author": {
        "name": "owner"
      },
      "categories": ["developer-tools"],
      "version": "1.2.3",
      "repository_url": "https://github.com/example/example-plugin",
      "license": "MIT",
      "manifest_path": "package.json",
      "instructions_url": "https://github.com/example/example-plugin#readme"
    }
  ]
}
```

source feed 不允许：

- 内嵌插件源码、二进制、base64 压缩包或可执行脚本；
- 未经约束的 HTML、JavaScript 或 CSS；
- 需要 DSHC 带凭据访问的私有仓库；
- 与其他 source 的内部数据库 ID 绑定的字段；
- 只在 source 内可解释、无法长期复现的安装命令。

feed 的 `revision` 必须稳定。优先使用 source commit SHA、内容摘要或明确的时间戳；同步结果要记录 `ETag`、`Last-Modified` 和内容摘要。

### 6.3 Source adapter 生命周期

每个 adapter 执行以下步骤：

1. 校验配置和 endpoint；
2. 使用明确的 connect/request/read timeout 拉取内容；
3. 处理最多限定次数的重定向，并限制最终 host；
4. 限制 response body 大小；
5. 解码 JSON 并校验 `schema_version`；
6. 将 source 私有字段映射为内部 DTO；
7. 返回带 source revision 的 snapshot；
8. 失败时返回可分类错误，不返回 secret、Authorization header 或完整 response body。

推荐 retry 规则：网络错误和 5xx 最多重试 3 次，采用有界指数退避；4xx 默认不重试；429 只尊重合法且有上限的 `Retry-After`。单个 source 的失败不影响其他 source。

## 7. 聚合、去重和冲突处理

### 7.1 Source 内去重

同一个 snapshot 中出现相同 identity 时：

- 保留第一条可解析记录作为候选；
- 合并非冲突的 category；
- 对 description、version、install hint 等冲突字段生成诊断；
- snapshot 标记为 `partially_valid`，但不能静默选择不确定的安装信息；
- 若冲突涉及 repository URL 或 owner/project，整条记录拒绝。

### 7.2 跨 source 合并

同一 identity 来自多个 source 时，向用户只返回一个 `CatalogItem`，并保留全部 provenance。字段选择规则固定为：

1. source priority 高者优先；
2. 同 priority 时以 source ID 字典序稳定裁决；
3. categories 取所有已验证 source 的并集；
4. `source_ids` 和 provenance 始终取并集；
5. repository URL、install hint、license 等安全相关字段只取胜出 source，不做字符串拼接；
6. 若高优先级 source 的字段为空，可以使用低优先级 source 的非空字段，并记录字段来源；
7. 任何冲突都写入 sync diagnostics，供维护者处理。

不使用“最新更新时间自动覆盖一切”的隐式规则，因为 source 更新时间可能不可信，也无法表达官方 source 的审核优先级。

### 7.3 排序

API 默认排序必须稳定。推荐顺序：

1. `featured` 或官方置顶权重；
2. 名称的 locale-independent normalized key；
3. `identity_key` 作为最终 tie-breaker。

用户指定 `updated`、`name` 或 `relevance` 时，仍然追加 `identity_key`，避免分页期间顺序跳动。

## 8. HTTP 接口

基础地址示例：`https://hub.example.com/api/v1`。接口只分发元数据和指向 GitHub 的链接，不提供插件二进制下载接口。

### 8.1 通用约定

- Content-Type：请求和响应使用 `application/json`；
- 时间：RFC 3339 UTC；
- ID：不暴露数据库自增 ID；
- 分页：第一版使用 `limit` + opaque `cursor`，默认 24，最大 100；
- 缓存：目录响应支持 `ETag`、`Last-Modified` 和 `304 Not Modified`；
- 错误：使用统一 `code`、`message`、`request_id` 和可选 `details`；
- API 版本只在 `/api/v1` 路径中表达，响应不依赖客户端猜测版本；
- 未知 query 参数默认忽略，未知 JSON 字段默认忽略，未知必填版本拒绝。

错误响应示例：

```json
{
  "error": {
    "code": "invalid_repository_url",
    "message": "repository_url must be a public HTTPS GitHub repository",
    "request_id": "req_01..."
  }
}
```

### 8.2 公开查询接口

| 方法 | 路径 | 用途 |
| --- | --- | --- |
| GET | `/api/v1/plugins` | 分页查询、搜索、过滤和排序 |
| GET | `/api/v1/plugins/{id}` | 查看插件详情和 provenance 摘要 |
| GET | `/api/v1/categories` | 获取 canonical 分类 |
| GET | `/api/v1/sources` | 获取公开 source 摘要和健康状态 |
| GET | `/api/v1/catalog/version` | 获取目录版本和生成时间 |
| GET | `/healthz` | 进程存活检查 |
| GET | `/readyz` | 数据库和最近发布状态检查 |

`GET /api/v1/plugins` 建议参数：

```text
q            可选，搜索 name / description / author
category     可重复，按 category id 过滤
source       可重复，按 source id 过滤
sort         featured | relevance | updated | name
limit        1..100，默认 24
cursor       不透明分页游标
```

响应示例：

```json
{
  "data": [
    {
      "id": "plg_6e...",
      "name": "Example Plugin",
      "description": "Plain text description.",
      "author": {"name": "example"},
      "categories": [{"id": "developer-tools", "name": "开发工具"}],
      "version": "1.2.3",
      "repository_url": "https://github.com/example/example-plugin",
      "source_ids": ["official"],
      "install": {
        "package_name": "example-plugin",
        "manifest_path": "package.json",
        "install_mode": "auto",
        "verified_at": "2026-08-17T00:00:00Z",
        "instructions_url": "https://github.com/example/example-plugin#readme"
      },
      "indexed_at": "2026-08-17T00:00:00Z"
    }
  ],
  "page": {
    "limit": 24,
    "next_cursor": "eyJvZmZzZXQiOjI0fQ"
  },
  "meta": {
    "catalog_version": "cat_20260817_000000",
    "generated_at": "2026-08-17T00:00:00Z"
  }
}
```

详情接口额外返回：

- 完整 provenance（公开 source 名、revision、同步时间）；
- `license`、GitHub 默认分支和公开更新时间（如果已验证）；
- 结构化安装规格（`package_name`、`manifest_path`、`install_mode`、`verified_at`）和安装说明 URL；
- 受限的 source diagnostics 摘要；
- 当前发布状态。

详情接口不返回内部 token、审核人、source 私有 endpoint、数据库键或未发布候选版本。

### 8.3 提交接口

D3 已冻结为 GitHub OAuth + 人工审核，接口：

| 方法 | 路径 | 用途 |
| --- | --- | --- |
| POST | `/api/v1/submissions` | 提交 GitHub 仓库 URL |
| GET | `/api/v1/submissions/{id}` | 查看当前用户提交状态 |
| POST | `/api/v1/submissions/{id}/forward` | 生成/执行已支持的第三方转交 |
| GET | `/api/v1/submission-targets` | 获取第三方 source 能力摘要 |

提交请求只允许结构化字段：

```json
{
  "repository_url": "https://github.com/example/example-plugin",
  "name": "Example Plugin",
  "description": "Optional user supplied summary.",
  "categories": ["developer-tools"],
  "target_source_id": "official"
}
```

服务端应优先从公开 GitHub 元数据和插件 manifest 读取名称、作者、版本和描述；用户输入只作为待审核建议，不应直接覆盖已验证字段。

提交接口必须具备：身份绑定、幂等键、每用户/每 IP 速率限制、请求体大小限制、仓库 URL 规范化、重复 identity 检测和审计记录。

### 8.4 Source discovery

可选提供 `GET /.well-known/dshc-source.json`，让第三方 source 发布自己的描述：

```json
{
  "schema_version": 1,
  "source_id": "community-example",
  "name": "Example Community",
  "feed_url": "https://example.org/dshc/plugins.json",
  "contact_url": "https://example.org/contact",
  "capabilities": ["read"]
}
```

第一版可以只通过 DSHC-Hub 管理配置注册 source，不要因为 discovery 而自动接入任意互联网地址。

## 9. 提交流程和审核

### 9.1 官方 source

推荐状态机：

```text
received
  → validated
  → awaiting_review
  → accepted ───────────────→ published
  → rejected
  → needs_changes → received
```

验证包括：

- GitHub URL 是公开仓库；
- owner、project 和 URL 可解析；
- 仓库存在可识别的 DSH 插件 manifest，或用户明确提交为待发现条目；
- 名称、描述、分类和版本满足字段约束；
- license 状态可展示；
- 没有把安装命令、HTML 或脚本当作元数据保存；
- identity 不与已发布条目冲突，或冲突理由明确。

人工审核必须能看到 source、revision、抓取时间、验证结果、变更 diff 和最终 provenance。审核动作写入 audit log，不能只修改一行 status。

### 9.2 第三方 source 转交

第一版使用 `GuidanceTarget`：

- 展示第三方 source 的投稿 URL；
- 生成符合该 source contract 的 JSON/Markdown/PR 模板；
- 允许用户复制模板或打开 GitHub Issue/PR 页面；
- 不要求 DSHC-Hub 保存第三方 token；
- 不把“已生成提交模板”误标为“已提交”。

只有在明确实现了 `SubmissionTarget` adapter、权限、重试、审计和撤销策略后，才能提供自动 Issue/PR/API 转交。

## 10. Rust 工程结构

建议从单 workspace、少量 module 开始，避免第一版过度拆成微服务：

```text
src/
├── main.rs
├── config.rs
├── error.rs
├── domain/
│   ├── catalog.rs
│   ├── identity.rs
│   ├── category.rs
│   ├── source.rs
│   └── submission.rs
├── application/
│   ├── catalog_service.rs
│   ├── aggregation_service.rs
│   ├── submission_service.rs
│   └── sync_service.rs
├── adapters/
│   ├── github.rs
│   ├── http_json_source.rs
│   ├── guidance_target.rs
│   ├── postgres_catalog.rs
│   └── in_memory_catalog.rs
└── http/
    ├── router.rs
    ├── dto.rs
    ├── plugins.rs
    ├── categories.rs
    ├── submissions.rs
    └── health.rs
```

推荐依赖边界：

| 依赖 | 责任 |
| --- | --- |
| `axum` | HTTP 路由、extractor、response |
| `tokio` | 异步运行时和受控并发 |
| `serde` / `serde_json` | 外部 DTO 和 API JSON |
| `reqwest` | source 与 GitHub HTTP adapter |
| `url` | URL 解析和规范化 |
| `semver` | 可选版本校验 |
| `sqlx` | PostgreSQL adapter 和 migrations |
| `thiserror` | 内部错误分类 |
| `tracing` | 结构化日志和 span |
| `tower-http` | CORS、trace、压缩和 request limit |
| `sha2` | identity 和内容摘要 |

依赖应按实际 seam 引入。比如 HTTP handler 不直接依赖 `reqwest`，source adapter 不直接构造 Axum response。

### 10.1 Application module interface

HTTP 层只依赖 application module：

```rust
#[async_trait]
pub trait CatalogQueries: Send + Sync {
    async fn list(&self, query: CatalogQuery)
        -> Result<CatalogPage, CatalogError>;
    async fn get(&self, id: &CatalogItemId)
        -> Result<Option<CatalogItem>, CatalogError>;
    async fn categories(&self)
        -> Result<Vec<Category>, CatalogError>;
}

#[async_trait]
pub trait SubmissionCommands: Send + Sync {
    async fn submit(&self, command: SubmitPlugin)
        -> Result<SubmissionReceipt, SubmissionError>;
    async fn get_status(&self, id: &SubmissionId, actor: Actor)
        -> Result<SubmissionStatus, SubmissionError>;
}
```

这些接口包含的不只是类型签名，还包含分页稳定性、可见性、错误分类和权限规则；测试应该穿过同一个 interface 验证行为。

### 10.2 Repository interface

```rust
#[async_trait]
pub trait CatalogRepository: Send + Sync {
    async fn begin_snapshot(&self, source: &SourceId)
        -> Result<SnapshotWriter, RepositoryError>;
    async fn publish_snapshot(&self, snapshot: SnapshotId)
        -> Result<CatalogVersion, RepositoryError>;
    async fn list_published(&self, query: CatalogQuery)
        -> Result<CatalogPage, RepositoryError>;
    async fn find_identity(&self, identity: &PluginIdentity)
        -> Result<Option<CatalogItem>, RepositoryError>;
}
```

真实 PostgreSQL adapter 和 in-memory fake 必须实现相同 interface。不要在 handler 中用 SQL 旁路 repository，否则测试和迁移会分裂。

## 11. 数据库设计

D6 已冻结为 PostgreSQL，至少有以下表：

| 表 | 关键字段 | 约束/用途 |
| --- | --- | --- |
| `sources` | `id`, `name`, `endpoint`, `priority`, `enabled` | source 注册和能力 |
| `source_snapshots` | `id`, `source_id`, `revision`, `content_digest`, `status` | last-known-good 和审计 |
| `plugin_identities` | `owner_key`, `project_key`, `repository_url`, `identity_digest` | 三元组唯一约束 |
| `catalog_items` | `identity_id`, 展示字段、状态 | 对外发布项 |
| `plugin_provenance` | `catalog_item_id`, `source_id`, `revision`, `field_sources` | 去重来源和字段胜出记录 |
| `categories` | `id`, 双语名、排序 | canonical taxonomy |
| `plugin_categories` | `plugin_id`, `category_id` | 多对多 |
| `submissions` | `actor_id`, URL、状态、审计字段 | 官方投稿队列 |
| `sync_runs` | source、开始/结束时间、错误摘要 | 同步可观测性 |
| `audit_events` | actor、action、target、diff digest | 管理动作审计 |

发布操作必须是事务性的：先写新的 normalized snapshot，再在同一事务中切换 source current pointer 或 catalog version。读取始终只读取已发布版本。

实现偏差（相对表清单，功能等价，D8 一并固化）：

- `plugin_provenance` 未建独立表：provenance（含 `field_sources`）内嵌为 `catalog_items.provenance_jsonb`；
- 新增 `catalog_meta`（单行：version / version_seq / published_at）承担目录版本推进；
- `submissions` 增加 `identity_jsonb`（存完整三元组，`identity_digest` 仅作索引）与
  `UNIQUE (actor_id, idempotency_key)`、open 状态 identity 部分唯一索引（防 TOCTOU）；
- `sync_runs` 增加 `conflicts_jsonb`（跨 source 合并冲突，§7.2 第 7 条）；
- `catalog_items` 增加 `default_branch`（§8.2 详情返回）。

如果最终选择 SQLite 或静态文件，必须仍然实现同一 `CatalogRepository` interface，并提供原子临时文件写入 + rename；不要让文件格式泄漏到 HTTP DTO。

## 12. 安全和隐私

### 12.1 URL 和网络访问

- 用户可提交的 URL 只能通过 `CanonicalGithubUrl` parser；
- source endpoint 来自服务器配置，不来自用户请求；
- 禁止把用户 URL 当作服务端任意 fetch 目标，防止 SSRF；
- source adapter 使用 host allowlist、超时、响应体上限和重定向限制；
- GitHub API token 只在 server adapter 中使用，日志中永不出现；
- 对外只返回 HTTPS GitHub URL。

### 12.2 内容安全

- API 返回纯文本或明确受限 Markdown；
- Web 页面必须对 name、description、author、license 做 escaping；
- 不返回 source 的原始 HTML、脚本、二进制和未审核命令；安装字段只返回结构化 package spec，不返回可执行命令字符串；
- 不在 catalog item 中保存 access token、Cookie、Authorization header 或私有仓库内容；
- 所有 source 输入都经过长度、Unicode、控制字符和字段数量限制。

### 12.3 投稿和管理安全

- 投稿必须有身份或强速率限制；使用 GitHub OAuth（D3 已冻结），但 OAuth token 只用于身份确认；
- 管理操作需要角色检查并写 audit event；
- 第三方转交默认不持有第三方凭据；
- 幂等键防止重复创建投稿；
- 删除/下架使用 soft state，保留审计和 provenance，不做不可追溯的物理删除。

### 12.4 DSHC 集成

DSHC 当前渲染器启用 sandbox、关闭 Node integration，外部 HTTPS 由 Electron 的 `shell.openExternal` 处理。服务端必须把 DSHC 当作不可信客户端：不依赖客户端隐藏字段、不返回秘密、不要求把 GitHub token 放入 DSHC。

若 DSHC 内嵌市场页面，API 需要明确的 CORS allowlist。不能用带凭据的 `*`；若查询接口无需 cookie，优先保持无凭据跨域只读。

自动安装（D5）：Hub 只负责返回经过校验的结构化安装规格；`dsh plugin` 命令由 DSHC 客户端在用户明确确认后构造和执行。服务端不接收、不转发、不执行任何安装命令字符串，也不为此扩大 API 权限。

## 13. 可观测性和故障策略

结构化日志字段：

```text
request_id
source_id
sync_run_id
catalog_version
operation
duration_ms
result
error_code
```

禁止日志字段：Authorization、Cookie、OAuth token、完整 source response、用户提交的潜在敏感文本和完整内部堆栈。

指标建议：

- `http_requests_total`、`http_request_duration_ms`；
- `source_sync_total`、`source_sync_duration_ms`；
- `source_sync_failures_total`；
- `catalog_items_published`；
- `submission_total{status}`；
- `github_rate_limit_remaining`；
- `catalog_last_success_timestamp`。

故障处理：

- source 拉取失败：保留 last-known-good，标记 source degraded；
- normalization 单条失败：跳过条目并记录诊断；超过失败比例阈值时整份 snapshot 不发布；
- database 不可用：API readiness 失败，已有进程不应宣称能写入；
- GitHub API 限流：退避并显示 source stale，不清空条目；
- Hub 整体不可用：DSHC 市场页面显示可理解的离线状态，不影响 Harness 主流程和 Standard 会话；
- 禁用/移除 source：禁用只停止拉取与合并贡献，其条目在下次成功发布时随投影
  重建移除（不立即清除；同步失败不清空目录）；移除配置同理（D8 固化）；
- `/metrics` 与 `/.well-known/dshc-source.json` 未加认证：建议部署时限制内网访问。

## 14. 测试策略

### 14.1 Domain tests

- GitHub URL 的大小写、`.git`、尾斜杠、query、fragment 规范化；
- 非 HTTPS、非 github.com、空 owner/repo、控制字符被拒绝；
- 同一三元组 identity digest 稳定；
- 不同链接即使同名也不冲突；
- category mapping、未知分类回退和多分类合并；
- SemVer 合法/非法/缺失；
- HTML、控制字符和超长字段拒绝或清理。

### 14.2 Source adapter tests

- 合法 feed 解析；
- schema version 不兼容；
- 4xx、5xx、429、超时、截断响应；
- ETag/Last-Modified 条件请求；
- 重定向超出 allowlist；
- 单条坏数据不会绕过整体校验；
- token 和完整 response 不进入错误信息。

### 14.3 Application tests

- source 内去重和冲突诊断；
- 跨 source priority 合并；
- 失败 snapshot 不替换 last-known-good；
- 事务发布和 catalog version 单调性；
- cursor 分页稳定，重复读取不会漏项；
- submission 状态机不可跳过审核；
- guidance target 不被误标为已提交。

### 14.4 HTTP/integration tests

- API DTO 与 OpenAPI/fixture 契约一致；
- 过滤、搜索、排序、分页和 ETag；
- CORS 只允许配置来源；
- rate limit、body limit 和统一错误；
- 未发布 item 不会出现在公开查询；
- Hub 不可用时 DSHC client 可显示错误而不阻塞启动。

### 14.5 安全和发布门禁

```text
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all
cargo audit
cargo deny check
```

生产发布前还要验证：migration 可从空库执行、从上一版本升级、备份可恢复、sync 可重复执行、公开 API 不泄露 secret、单 source 失败不会清空目录。

## 15. 配置和部署

建议配置项：

```text
DSHC_HUB_HTTP_BIND=0.0.0.0:8080
DSHC_HUB_DATABASE_URL=postgres://...
DSHC_HUB_PUBLIC_BASE_URL=https://hub.example.com
DSHC_HUB_CORS_ORIGINS=https://hub.example.com,http://127.0.0.1
DSHC_HUB_SOURCE_CONFIG=/etc/dshc-hub/sources.toml
DSHC_HUB_GITHUB_TOKEN=<server secret>
DSHC_HUB_RUST_LOG=info
```

配置要求：

- 生产 secret 由平台 secret manager 注入，不进入仓库和镜像层；
- `sources.toml` 只注册明确允许的 source；
- `/healthz` 不检查外部 source，`/readyz` 检查数据库和最近 catalog 状态；
- API、sync worker 和数据库使用最小网络权限；
- 生产部署启用 HTTPS、压缩、请求体上限和反向代理超时；
- 数据库至少每日备份，保留 sync snapshot 和 audit log 的恢复窗口。

推荐最小部署拓扑：

```text
reverse proxy / TLS
        │
        ├── dshc-hub serve ─── PostgreSQL
        │
        └── scheduler ──────── dshc-hub sync
```

## 16. 开发里程碑

### M0：决策和契约

- 确认 D1-D7；
- 固化 identity、category taxonomy、source JSON schema v1；
- 固化 API fixtures 和错误码；
- 建立 Rust workspace、CI 和文档检查。

### M1：只读聚合骨架

- 完成 domain module、in-memory repository、canonicalization；
- 完成一个 JSON source adapter；
- 完成 `/plugins`、`/plugins/{id}`、`/categories`、健康接口；
- 完成去重、排序、ETag 和 last-known-good。

### M2：官方 source 和持久化

- 接入 PostgreSQL 或最终确认的存储 adapter；
- 增加 migrations、sync_runs、catalog version；
- 接入官方 source；
- 增加管理查看和下架能力。

### M3：官方投稿

- 完成身份、rate limit、submission 状态机；
- 完成 GitHub 公共元数据校验和人工审核；
- 完成重复 identity 检测与审核动作审计（audit log）；
- 与 DSHC 页面联调。

范围说明（D8 固化）：审核面板的"变更 diff / source revision / 抓取时间"视图
（§9.1）列为后续迭代；当前 admin 接口提供诊断、GitHub 元数据、安装规格与
`/admin/sync-runs` 的跨 source 冲突诊断。

### M4：第三方 source 引导

- 完成 source discovery/registry；
- 完成 guidance target、模板和转交状态；
- 只有出现真实第三方写入需求时才实现专用 SubmissionTarget adapter。

## 17. 完成标准

服务端 v1 只有在以下条件全部满足时才算完成：

- source adapter、聚合器、repository 和 HTTP 层通过各自 interface 解耦；
- 同名不同 GitHub 三元组可以并存，同一三元组跨 source 能稳定去重；
- 单 source 失败保留 last-known-good；
- API 能完成分类浏览、搜索、详情和 GitHub 跳转所需的全部元数据查询；
- DSHC 不需要服务端秘密即可访问公开目录；
- 安装规格字段来自 manifest parser，只含结构化 package spec，不含可执行命令字符串；
- 投稿不会绕过审核直接发布（除非用户明确选择自动发布）；
- 服务端不托管、不执行插件代码；
- OpenAPI/fixtures、Rust tests、迁移、日志、指标和部署说明与实际行为一致；
- DSHC Hub 不可用时，DSHC Standard 启动和核心对话不受影响。

## 18. 决策签字记录

### 已冻结记录（2026-08-17）

```text
日期：2026-08-17
决策：D1
选择：以 DSHC / DSHC-Hub 为正式名称，保留 DHC / DHC-Hub 别名映射。
原因：issue #1 使用 DHC，项目已统一迁移到 DSHC 命名；别名映射保证旧引用兼容。
影响：README、域名、包名、接口文档和 UI 文案。
验证：两仓库文档和对外引用统一使用 DSHC；兼容层保留别名映射。

日期：2026-08-17
决策：D2
选择：优先 DSHC 内嵌官方页面，保留设置入口打开 Hub 完整 Web 页面的兜底。
原因：内嵌页面体验统一；在页面 seam 未稳定前保留完整 Web 页面兜底，不阻塞联调。
影响：CORS allowlist、页面打包和 API 消费方式；服务端两种方式都支持。
验证：内嵌页面联调通过；兜底外链在 DSHC 设置入口可访问。

日期：2026-08-17
决策：D3
选择：官方 source 投稿采用 GitHub OAuth 登录 + 人工审核后发布。
原因：降低滥用风险，符合 v1 风控要求。
影响：身份、反滥用、数据库和运营后台。
验证：submission 状态机不可跳过审核；OAuth token 只用于身份确认。

日期：2026-08-17
决策：D4
选择：第一版 source 统一使用 HTTPS JSON feed，通过服务端配置注册。
原因：收敛为只读拉取协议，边界清晰，利于稳定性和扩展。
影响：adapter 数量、同步任务和 source 维护成本。
验证：单个 JSON source adapter 完成端到端同步。

日期：2026-08-17
决策：D5
选择：自动安装方向：Hub 只返回结构化安装规格，DSHC 客户端在用户明确确认后构造并执行官方 dsh plugin 命令。
原因：降低安装摩擦；服务端不托管、不执行插件代码的边界不变。
影响：InstallHint 结构、安装规格校验、客户端确认流程和安全审计。
验证：服务端不返回可执行命令字符串；客户端按结构化 spec 构造命令并完成确认流程测试。

日期：2026-08-17
决策：D6
选择：官方 source 持久化采用 PostgreSQL + Rust API + 外部定时 sync worker。
原因：事务发布、审核队列、备份和部署形态明确。
影响：迁移、备份、审核队列和部署成本。
验证：migration 可从空库执行、可升级、可恢复。

日期：2026-08-17
决策：D7
选择：第三方 source 第一版只提供提交模板/链接转交，不自动转交、不保存第三方凭据。
原因：避免第一版接入多个写入 API 和安全边界扩大。
影响：GuidanceTarget、模板生成和转交状态。
验证：guidance target 不被误标为已提交。
```

### 冻结记录（2026-08-17，D8）

```text
日期：2026-08-17
决策：D8
选择：固化实现期确认的四项契约细节：(1) identity_key 对规范化 URL 再做 case-fold 后入哈希；
     (2) publish 是"投影重建 + 保留"：人工状态（hidden/rejected）与投稿发布项
     （provenance 标记 submission:）在重建时保留；(3) 禁用/移除 source 只停止
     拉取与合并贡献，条目随下次成功发布移除（同步失败不清空）；(4) §11 表结构偏差（provenance 内嵌 JSONB、
     catalog_meta、submissions 唯一约束、sync_runs.conflicts_jsonb）按功能等价固化。
原因：评审发现 identity 大小写变体去重不一致、publish 全表重建会撤销人工下架/删除投稿项、
     文档表清单与实现存在偏差；四项均需在文档与实现间保持一致。
影响：身份契约、目录重建语义、运维操作语义、数据库 schema 文档。
验证：identity 大小写变体稳定去重测试；隐藏状态跨 publish 保留回归测试；
     投稿发布项跨 publish 保留回归测试；schema 与迁移一致。
```

### 后续记录模板

每个新决策确认后追加如下记录，不覆盖历史：

```text
日期：YYYY-MM-DD
决策：D?
选择：...
原因：...
影响：...
验证：...
```
