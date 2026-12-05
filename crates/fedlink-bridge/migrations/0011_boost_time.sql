-- When the repost was made (Unix seconds), to list it among the posts.
ALTER TABLE boosts ADD COLUMN published BIGINT NOT NULL DEFAULT 0;
