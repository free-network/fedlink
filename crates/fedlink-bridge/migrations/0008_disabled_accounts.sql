-- An account of a multi-user source the admin turned off (spam): it posts
-- nothing, what it posted is withdrawn. Kept apart from `enabled`, which
-- follows the source's.
ALTER TABLE sources ADD COLUMN disabled BIGINT NOT NULL DEFAULT 0;
