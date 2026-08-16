-- DSHC-Hub 初始 schema（§11）。已发布的 migration 不再修改（sqlx checksum
-- 校验），后续变更一律新增 0002_*.sql。

-- 约束要点：
--   * plugin_identities 对三元组本身建立唯一约束（§5.2，不能只依赖哈希概率）；
--   * 发布是投影重建 + catalog_meta 版本推进（事务内完成，§11）；
--   * 删除/下架使用 soft state（status），保留审计与 provenance（§12.3）。

CREATE TABLE sources (
    id                   TEXT PRIMARY KEY,
    display_name         TEXT NOT NULL,
    kind                 TEXT NOT NULL,
    endpoint             TEXT NOT NULL,
    priority             INT  NOT NULL DEFAULT 0,
    enabled              BOOL NOT NULL DEFAULT TRUE,
    last_successful_sync TIMESTAMPTZ,
    last_error_jsonb     JSONB
);

CREATE TABLE source_snapshots (
    id                TEXT PRIMARY KEY,
    source_id         TEXT NOT NULL REFERENCES sources(id),
    revision          TEXT NOT NULL,
    content_digest    TEXT NOT NULL,
    status            TEXT NOT NULL,
    items_jsonb       JSONB NOT NULL,
    etag              TEXT,
    last_modified     TEXT,
    diagnostics_jsonb JSONB NOT NULL DEFAULT '[]',
    fetched_at        TIMESTAMPTZ NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_snapshots_source ON source_snapshots (source_id, fetched_at DESC);

CREATE TABLE plugin_identities (
    identity_digest TEXT PRIMARY KEY,
    owner_key       TEXT NOT NULL,
    project_key     TEXT NOT NULL,
    repository_url  TEXT NOT NULL,
    UNIQUE (owner_key, project_key, repository_url)
);

CREATE TABLE catalog_items (
    id                    TEXT PRIMARY KEY,
    identity_digest       TEXT NOT NULL REFERENCES plugin_identities(identity_digest),
    name                  TEXT NOT NULL,
    description           TEXT NOT NULL,
    author_name           TEXT NOT NULL,
    version               TEXT,
    raw_version           TEXT,
    repository_url        TEXT NOT NULL,
    source_ids_jsonb      JSONB NOT NULL,
    provenance_jsonb      JSONB NOT NULL,
    install_jsonb         JSONB NOT NULL,
    license               TEXT,
    repository_updated_at TIMESTAMPTZ,
    indexed_at            TIMESTAMPTZ NOT NULL,
    catalog_version       TEXT NOT NULL,
    status                TEXT NOT NULL
);
CREATE INDEX idx_catalog_status ON catalog_items (status);
CREATE INDEX idx_catalog_name ON catalog_items (name);

CREATE TABLE categories (
    id         TEXT PRIMARY KEY,
    name_zh    TEXT NOT NULL,
    name_en    TEXT NOT NULL,
    sort_order INT  NOT NULL,
    enabled    BOOL NOT NULL DEFAULT TRUE
);

CREATE TABLE plugin_categories (
    plugin_id   TEXT NOT NULL REFERENCES catalog_items(id),
    category_id TEXT NOT NULL REFERENCES categories(id),
    PRIMARY KEY (plugin_id, category_id)
);

CREATE TABLE submissions (
    id                 TEXT PRIMARY KEY,
    actor_id           TEXT NOT NULL,
    repository_url     TEXT NOT NULL,
    identity_digest    TEXT,
    name               TEXT,
    description        TEXT,
    categories_jsonb   JSONB NOT NULL,
    target_source_id   TEXT NOT NULL,
    status             TEXT NOT NULL,
    github_meta_jsonb  JSONB,
    install_hint_jsonb JSONB,
    diagnostics_jsonb  JSONB NOT NULL DEFAULT '[]',
    idempotency_key    TEXT,
    created_at         TIMESTAMPTZ NOT NULL,
    updated_at         TIMESTAMPTZ NOT NULL
);
CREATE INDEX idx_submissions_status ON submissions (status);
CREATE INDEX idx_submissions_identity ON submissions (identity_digest);
CREATE INDEX idx_submissions_idem ON submissions (actor_id, idempotency_key);

CREATE TABLE sync_runs (
    id             TEXT PRIMARY KEY,
    source_id      TEXT NOT NULL,
    started_at     TIMESTAMPTZ NOT NULL,
    finished_at    TIMESTAMPTZ,
    status         TEXT NOT NULL,
    error_summary  TEXT,
    items_count    INT NOT NULL DEFAULT 0
);
CREATE INDEX idx_sync_runs_started ON sync_runs (started_at DESC);

CREATE TABLE audit_events (
    id           TEXT PRIMARY KEY,
    actor        TEXT NOT NULL,
    action       TEXT NOT NULL,
    target       TEXT NOT NULL,
    detail_jsonb JSONB NOT NULL DEFAULT '{}',
    created_at   TIMESTAMPTZ NOT NULL
);
CREATE INDEX idx_audit_created ON audit_events (created_at DESC);

CREATE TABLE catalog_meta (
    id           INT PRIMARY KEY,
    version      TEXT,
    version_seq  INT NOT NULL DEFAULT 0,
    published_at TIMESTAMPTZ
);
INSERT INTO catalog_meta (id) VALUES (1);

-- canonical taxonomy（§5.4）：分类 ID 是 API 稳定值。
INSERT INTO categories (id, name_zh, name_en, sort_order, enabled) VALUES
    ('agent',            '智能体', 'Agent',            10, TRUE),
    ('developer-tools',  '开发工具', 'Developer Tools', 20, TRUE),
    ('workflow',         '工作流', 'Workflow',         30, TRUE),
    ('ui',               '界面',   'UI',               40, TRUE),
    ('productivity',     '效率',   'Productivity',     50, TRUE),
    ('integration',      '集成',   'Integration',      60, TRUE),
    ('knowledge',        '知识库', 'Knowledge',        70, TRUE),
    ('security',         '安全',   'Security',         80, TRUE),
    ('other',            '其他',   'Other',            90, TRUE);
