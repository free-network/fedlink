-- Runs on SQLite and on Postgres alike: keep to portable SQL (TEXT, BIGINT, no AUTOINCREMENT/SERIAL).

CREATE TABLE meta (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
);

-- One bridged account per source.
CREATE TABLE sources (
    name TEXT PRIMARY KEY,
    display_name TEXT,
    summary TEXT,
    site TEXT,
    feed_path TEXT,
    owner_key TEXT,
    enabled BIGINT NOT NULL,
    -- The account's RSA keypair (PEM) for HTTP signatures.
    private_key TEXT NOT NULL,
    public_key TEXT NOT NULL,
    -- Inbox shard: version last written, changes so far, and the change it reflects.
    inbox_version BIGINT NOT NULL DEFAULT 0,
    inbox_change BIGINT NOT NULL DEFAULT 0,
    inbox_published BIGINT NOT NULL DEFAULT 0,
    last_sync BIGINT,
    last_error TEXT
);

CREATE TABLE followers (
    source TEXT NOT NULL,
    actor TEXT NOT NULL,
    -- Shared inbox when the actor has one.
    inbox TEXT NOT NULL,
    PRIMARY KEY (source, actor)
);

CREATE TABLE following (
    source TEXT NOT NULL,
    actor TEXT NOT NULL,
    accepted BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (source, actor)
);

-- Everything published for a source, by fedlink post id (feed entry id or outbox entry id).
CREATE TABLE posts (
    source TEXT NOT NULL,
    post TEXT NOT NULL,
    ap_id TEXT NOT NULL UNIQUE,
    content TEXT NOT NULL,
    url TEXT,
    in_reply_to TEXT,
    published BIGINT NOT NULL,
    deleted BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (source, post)
);

-- Outbox commands already carried out.
CREATE TABLE commands_done (
    source TEXT NOT NULL,
    entry TEXT NOT NULL,
    PRIMARY KEY (source, entry)
);

-- Inbox entries; `ap` is the ActivityPub id a Delete or Undo refers to.
CREATE TABLE inbox (
    source TEXT NOT NULL,
    id TEXT NOT NULL,
    ap TEXT NOT NULL,
    at BIGINT NOT NULL,
    entry TEXT NOT NULL,
    PRIMARY KEY (source, id)
);
CREATE INDEX inbox_ap ON inbox (ap);

-- Remote actors seen (for HTTP signature checks and delivery).
CREATE TABLE actors (
    id TEXT PRIMARY KEY,
    handle TEXT NOT NULL,
    name TEXT,
    inbox TEXT NOT NULL,
    shared_inbox TEXT,
    public_key TEXT NOT NULL,
    fetched_at BIGINT NOT NULL
);
