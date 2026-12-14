-- Actor URIs an account also is (`alsoKnownAs`): the accounts that may move
-- here. A JSON array; NULL for none. Its own column: an extractor's sync
-- rewrites the profile, not this.
ALTER TABLE sources ADD COLUMN also_known_as TEXT;
