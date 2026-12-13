-- What an outbox command was and when it was carried out: follows and likes
-- are rate-limited per account. NULL for commands done before.
ALTER TABLE commands_done ADD COLUMN kind TEXT;
ALTER TABLE commands_done ADD COLUMN at BIGINT;
-- Remote posts an account liked (its outboxes' `like`), kept to undo the like.
CREATE TABLE likes (
    source TEXT NOT NULL,
    object TEXT NOT NULL,
    at BIGINT NOT NULL,
    PRIMARY KEY (source, object)
);
-- A remote actor's avatar (its `icon` URL) and profile page (`url`), shown
-- with its notes.
ALTER TABLE actors ADD COLUMN avatar TEXT;
ALTER TABLE actors ADD COLUMN url TEXT;
-- The app a registration came through: NULL for the portal page, else a
-- client app's path (`client_apps`, e.g. Radica's), whose meta contract
-- instance holds it.
ALTER TABLE app_keys ADD COLUMN app_path TEXT;
