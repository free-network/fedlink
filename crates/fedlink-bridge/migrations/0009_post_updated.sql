-- When a post was last edited (unix seconds): sent as the Note's `updated`,
-- without which Mastodon ignores an Update's new content.
ALTER TABLE posts ADD COLUMN updated BIGINT;
