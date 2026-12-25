-- Position in the Bluesky Jetstream, saved periodically so a restarted server
-- resumes where it left off.
CREATE TABLE jetstream_checkpoints (
    key TEXT PRIMARY KEY,
    time_us BIGINT NOT NULL,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- Posts from watched users that have been read from the Jetstream. Rows are kept
-- for a while after completion so replayed events never notify anyone twice.
CREATE TABLE post_queue (
    post_id TEXT PRIMARY KEY,
    -- Raw Jetstream event JSON, cleared once the post is completed
    event TEXT,
    received_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    completed_at TIMESTAMP
);

CREATE INDEX idx_post_queue_pending ON post_queue(received_at) WHERE completed_at IS NULL;
CREATE INDEX idx_post_queue_completed_at ON post_queue(completed_at);
