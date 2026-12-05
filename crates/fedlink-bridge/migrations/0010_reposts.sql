-- A repost with words: the post it quotes (its ActivityPub id).
ALTER TABLE posts ADD COLUMN quote TEXT;
-- A repost without words: a boost of the post it shares, kept to undo it.
CREATE TABLE boosts (
    source TEXT NOT NULL,
    post TEXT NOT NULL,
    object TEXT NOT NULL,
    PRIMARY KEY (source, post)
);
