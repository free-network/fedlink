-- What a post shows: a JSON array of media refs (see media.rs). NULL: nothing.
ALTER TABLE posts ADD COLUMN attachments TEXT;
-- An account's avatar: a media ref.
ALTER TABLE sources ADD COLUMN avatar TEXT;
-- The media refs a post or avatar named, the only ones /media serves. A media
-- contract's bytes stay on the node (data NULL); an inline data: image is kept
-- here, base64.
CREATE TABLE media (
  ref TEXT PRIMARY KEY,
  mime TEXT,
  data TEXT
);
