-- D8 / 双轮审查修复（2026-08-17）：
--   * submissions.identity_jsonb（存完整三元组，identity_digest 仅作索引）；
--   * submissions 幂等键唯一约束 + open 状态 identity 部分唯一索引（防 TOCTOU，安全审查 M5）；
--   * catalog_items.default_branch（§8.2 详情返回，审查 L2）；
--   * sync_runs.conflicts_jsonb（跨 source 合并冲突，§7.2 第 7 条）。

ALTER TABLE submissions ADD COLUMN identity_jsonb JSONB;

CREATE UNIQUE INDEX uniq_submissions_idem ON submissions (actor_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE UNIQUE INDEX uniq_submissions_open_identity ON submissions (identity_digest)
    WHERE status IN ('received', 'validated', 'awaiting_review', 'accepted');

ALTER TABLE catalog_items ADD COLUMN default_branch TEXT;

ALTER TABLE sync_runs ADD COLUMN conflicts_jsonb JSONB NOT NULL DEFAULT '[]';
