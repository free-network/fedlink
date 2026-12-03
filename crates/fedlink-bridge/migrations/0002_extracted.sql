-- Extracted contracts (clover-extract). The source row holds the contract; the
-- bridge adds one account row per author, plus a group account, whose
-- `parent` is the source's name and whose name is `user.source`.
ALTER TABLE sources ADD COLUMN contract TEXT;
ALTER TABLE sources ADD COLUMN kind TEXT;
ALTER TABLE sources ADD COLUMN detected_kind TEXT;
ALTER TABLE sources ADD COLUMN parent TEXT;
-- NULL on the group account.
ALTER TABLE sources ADD COLUMN author TEXT;
CREATE INDEX sources_parent ON sources (parent);

-- Posts marked not safe for work by their source: sent as sensitive.
ALTER TABLE posts ADD COLUMN sensitive BIGINT NOT NULL DEFAULT 0;
