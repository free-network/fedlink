-- A banned persona: why (shown on its portal page). NULL: not banned.
ALTER TABLE personas ADD COLUMN banned TEXT;
