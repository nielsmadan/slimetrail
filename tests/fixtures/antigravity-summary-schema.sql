CREATE TABLE conversation_summaries(
 conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, step_count INTEGER,
 last_modified_time DATETIME, workspace_uris TEXT, status TEXT, source TEXT,
 parent_conversation_id TEXT, nesting_depth INTEGER, agent_name TEXT
);
CREATE TABLE conversation_parents(conversation_id TEXT PRIMARY KEY, parent_id TEXT);
CREATE VIRTUAL TABLE conversations_fts USING fts5(conversation_id UNINDEXED, chunk_index UNINDEXED, archived UNINDEXED, title, workspace UNINDEXED);
