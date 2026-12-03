-- Response shards now hold every request of the persona: rewrite them all.
UPDATE app_keys SET response_change = response_change + 1;
