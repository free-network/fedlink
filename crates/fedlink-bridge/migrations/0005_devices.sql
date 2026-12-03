-- Devices (portal app keys): a name, and unlinked ones are ignored.
ALTER TABLE app_keys ADD COLUMN device TEXT;
ALTER TABLE app_keys ADD COLUMN unlinked BIGINT NOT NULL DEFAULT 0;
-- Accounts that post what the persona's devices write in the portal.
ALTER TABLE sources ADD COLUMN portal_outbox BIGINT NOT NULL DEFAULT 0;
