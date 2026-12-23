-- Local interview data is independent of applications/contact state.
-- Sessions retain profile/document snapshots so later edits cannot rewrite history.
CREATE TABLE IF NOT EXISTS native_interview_profiles (
    id TEXT PRIMARY KEY,
    profile_json TEXT NOT NULL CHECK(json_valid(profile_json)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS native_interview_documents (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    folder TEXT NOT NULL DEFAULT '',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0, 1)),
    text TEXT NOT NULL,
    source_name TEXT,
    source_path TEXT,
    sha256 TEXT NOT NULL,
    chunk_count INTEGER NOT NULL CHECK(chunk_count >= 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS native_interview_documents_scope
    ON native_interview_documents(enabled, folder);

CREATE TABLE IF NOT EXISTS native_interview_chunks (
    document_id TEXT NOT NULL REFERENCES native_interview_documents(id),
    chunk_index INTEGER NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY(document_id, chunk_index)
);

CREATE TABLE IF NOT EXISTS native_interview_sessions (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    mode TEXT NOT NULL CHECK(mode IN ('copilot', 'mock')),
    created_at TEXT NOT NULL,
    ended_at TEXT,
    session_json TEXT NOT NULL CHECK(json_valid(session_json)),
    knowledge_snapshot_json TEXT NOT NULL CHECK(json_valid(knowledge_snapshot_json))
);
CREATE INDEX IF NOT EXISTS native_interview_sessions_recent
    ON native_interview_sessions(created_at DESC, id);
