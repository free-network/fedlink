-- The portal (fedlink_core::portal): badge holders, their app keys and requests.
CREATE TABLE personas (
    -- Viso persona key, base58.
    persona TEXT PRIMARY KEY,
    subdomain TEXT UNIQUE,
    -- The badge that admitted it, e.g. `poh:github:github:age1y:2026`.
    proof TEXT NOT NULL,
    created BIGINT NOT NULL
);

CREATE TABLE app_keys (
    -- base58; registered in the meta contract.
    app_key TEXT PRIMARY KEY,
    persona TEXT NOT NULL,
    -- The fedlink_core::portal::Registration (JSON), carried to a new meta contract.
    registration TEXT NOT NULL,
    -- Response shard: version last written, changes so far, and the change it reflects.
    response_version BIGINT NOT NULL DEFAULT 0,
    response_change BIGINT NOT NULL DEFAULT 1,
    response_published BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE requests (
    app_key TEXT NOT NULL,
    -- The request's log entry id; its response has the same id.
    id TEXT NOT NULL,
    persona TEXT NOT NULL,
    -- fedlink_core::portal::Request and Outcome, JSON.
    request TEXT NOT NULL,
    outcome TEXT NOT NULL,
    at BIGINT NOT NULL,
    PRIMARY KEY (app_key, id)
);

-- The persona that owns (made or claimed) an account.
ALTER TABLE sources ADD COLUMN persona TEXT;
