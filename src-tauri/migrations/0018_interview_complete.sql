-- v17 sessions remain readable: new JSON fields use explicit serde defaults.
-- The index is content addressed, so edits cannot change historical snapshots.
CREATE TABLE IF NOT EXISTS native_interview_embeddings (
    content_hash TEXT NOT NULL,
    model TEXT NOT NULL,
    dimensions INTEGER NOT NULL CHECK(dimensions > 0),
    embedding BLOB NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(content_hash, model)
);
CREATE TABLE IF NOT EXISTS native_interview_questions (
    id TEXT PRIMARY KEY,
    question_json TEXT NOT NULL CHECK(json_valid(question_json)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS native_interview_preferences (
    id TEXT PRIMARY KEY CHECK(id = 'desktop'),
    preferences_json TEXT NOT NULL CHECK(json_valid(preferences_json)),
    updated_at TEXT NOT NULL
);
