-- Identifies who completed the post, so that somebody who didn't hear back from the
-- database can find out if it was them.
ALTER TABLE post_queue ADD COLUMN completed_by BIGINT;
