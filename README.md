# DSHC-Hub

DSHC 的聚合插件市场后端。它接入多个外部 source，校验、归一化、去重、分类并分发插件元数据；**不托管插件源码、不执行插件代码，也不替代 GitHub**。

完整设计文档见 [`docs/server-development.md`](docs/server-development.md)（D1–D7 已冻结）。

## 架构速览

```text
source fetch → 解码/schema 校验 → URL 归一化 → 元数据校验 → identity 计算
→ source 内去重 → 跨 source 合并 → category 映射 → 原子发布 catalog version → API 查询
```

- **技术栈**：Rust（axum / tokio / sqlx / PostgreSQL），单 workspace 单二进制。
- **进程形态**（§4.1）：`dshc-hub serve`（HTTP API）+ `dshc-hub sync`（外部 scheduler 触发的一次性同步）。
- **核心不变式**（§2.1 / §4.2）：单 source 失败保留 last-known-good，不清空市场；服务端不返回可执行命令字符串（D5）；source endpoint 只来自服务器配置（防 SSRF）。

## 快速开始

```bash
# 开发（无数据库 → 内存 repository，仅开发用）
cp examples/sources.toml.example sources.toml
cargo run -- serve

# 同步一次
cargo run -- sync

# 生产（D6：PostgreSQL）
DSHC_HUB_DATABASE_URL=postgres://... cargo run -- serve
```

## 配置

| 变量 | 说明 |
| --- | --- |
| `DSHC_HUB_HTTP_BIND` | 监听地址，默认 `0.0.0.0:8080` |
| `DSHC_HUB_DATABASE_URL` | PostgreSQL 连接串；未设置时回退内存 repository（仅开发） |
| `DSHC_HUB_PUBLIC_BASE_URL` | 对外基础地址（OAuth 回调跳转、well-known） |
| `DSHC_HUB_CORS_ORIGINS` | CORS allowlist，逗号分隔；空则关闭 CORS |
| `DSHC_HUB_SOURCE_CONFIG` | `sources.toml` 路径（source 注册只来自该文件） |
| `DSHC_HUB_GITHUB_TOKEN` | server adapter 用 GitHub token（永不进入日志/API） |
| `DSHC_HUB_ADMIN_TOKEN` | 管理端点 Bearer token |
| `DSHC_HUB_GITHUB_OAUTH_CLIENT_ID/SECRET` | 官方 source 投稿登录（D3） |

完整列表见 [`.env.example`](.env.example) 与文档 §15。

## HTTP 接口（`/api/v1`）

| 方法 | 路径 | 用途 |
| --- | --- | --- |
| GET | `/plugins` | 分页查询、搜索、过滤、排序（ETag/304） |
| GET | `/plugins/{id}` | 详情 + provenance + 结构化安装规格 |
| GET | `/categories` | canonical 分类 |
| GET | `/sources` | 公开 source 摘要与健康状态 |
| GET | `/catalog/version` | 目录版本和生成时间 |
| POST | `/submissions` | 提交 GitHub 仓库（登录 + 速率限制） |
| GET | `/submissions/{id}` | 当前用户提交状态 |
| POST | `/submissions/{id}` | needs_changes 后重新提交 |
| POST | `/submissions/{id}/forward` | 生成第三方 source 模板（D7） |
| GET | `/submission-targets` | 第三方 source 能力摘要 |
| GET/POST | `/auth/github/*` | GitHub OAuth（D3） |
| GET | `/healthz` `/readyz` `/metrics` | 健康与指标 |
| GET | `/.well-known/dshc-source.json` | Hub 自身描述（§8.4） |

管理端点（`DSHC_HUB_ADMIN_TOKEN` Bearer）：`/admin/submissions` 审核队列、`/admin/plugins/{id}/hide|unhide`、`/admin/sources`。

OpenAPI 契约：[`openapi.yaml`](openapi.yaml)。

## Source feed 契约（D4）

HTTPS JSON feed（示例见 [`examples/feed.example.json`](examples/feed.example.json)）：

- `schema_version: 1`、`source.id` 与配置一致、`revision` 必须稳定；
- 插件条目：`name`、`repository_url`（GitHub 仓库）、`description`、`categories`、`version`（可选 SemVer）、`license`、`manifest_path`、`instructions_url`；
- 禁止：内嵌源码/二进制/可执行脚本、未约束 HTML、私有仓库、安装命令字符串。

## 开发

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all
cargo audit && cargo deny check          # 需要 cargo install cargo-audit cargo-deny
```

PostgreSQL 集成测试（可选）：

```bash
DSHC_HUB_TEST_DATABASE_URL=postgres://postgres:postgres@localhost:5432/dshc_hub_test cargo test --test postgres
```

### 里程碑状态（§16）

| 里程碑 | 内容 | 状态 |
| --- | --- | --- |
| M0 | 决策、契约、workspace、CI | ✅ |
| M1 | 只读聚合骨架（in-memory、JSON adapter、查询接口、去重/排序/ETag/last-known-good） | ✅ |
| M2 | PostgreSQL、migrations、catalog version、管理查看/下架 | ✅ |
| M3 | OAuth 身份、rate limit、submission 状态机、GitHub 校验、人工审核（变更 diff 视图列为后续迭代，见文档 §16） | ✅ |
| M4 | source discovery/registry、guidance target、模板 | ✅ |

## 部署

推荐拓扑（§15）：

```text
reverse proxy / TLS
        │
        ├── dshc-hub serve ─── PostgreSQL
        │
        └── scheduler ──────── dshc-hub sync
```

镜像：`docker build -t dshc-hub . && docker run -p 8080:8080 dshc-hub serve`（需注入环境变量与 `sources.toml`）。
