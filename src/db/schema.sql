-- aicodemem SQLite schema v1. Derived/runtime metadata only; the wiki markdown is the source of truth.

CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

-- M2: per-session incremental scan cursors.
CREATE TABLE IF NOT EXISTS scan_cursors (
  client_id        TEXT NOT NULL,           -- claude_code | codex | opencode
  session_id       TEXT NOT NULL,
  mtime            INTEGER,                 -- JSONL change-detection
  file_size        INTEGER,                 -- JSONL change-detection
  last_byte_offset INTEGER DEFAULT 0,       -- JSONL ingest anchor
  last_rowid       INTEGER DEFAULT 0,       -- SQLite ingest anchor (opencode = session_message.seq)
  session_cwd      TEXT,                    -- Codex-only cached session cwd
  state            TEXT NOT NULL DEFAULT 'in_progress',  -- in_progress | complete
  last_scanned_at  INTEGER,                 -- ms
  ingested         INTEGER NOT NULL DEFAULT 0,           -- 0|1
  fail_count       INTEGER NOT NULL DEFAULT 0,           -- consecutive ingest failures (retry backoff)
  next_retry_ms    INTEGER,                 -- earliest ms to retry a failed session (NULL = anytime)
  PRIMARY KEY (client_id, session_id)
);

-- M3: heuristic + negative signals, aggregated cross-session.
CREATE TABLE IF NOT EXISTS signals (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  client_id    TEXT NOT NULL,
  session_id   TEXT NOT NULL,
  kind         TEXT NOT NULL,   -- repeated_command|error_then_fix|retry_storm|rejection|interrupt|clarification
  pattern      TEXT NOT NULL,   -- normalized pattern key (for cross-session frequency)
  project      TEXT,            -- cwd-derived project, nullable
  evidence     TEXT,            -- JSON: context before/after, no raw secrets
  created_at   INTEGER NOT NULL -- ms
);
CREATE INDEX IF NOT EXISTS signals_pattern_idx ON signals (kind, pattern, project);

-- Spec A: 一次性历史计数收敛 —— 同一 (会话, pattern) 本不该重复计数（历史重复是
-- ingest-后-persist bug 的产物）。建唯一索引前先去重，保留每组最小 id。
DELETE FROM signals WHERE id NOT IN (
  SELECT MIN(id) FROM signals GROUP BY client_id, session_id, kind, pattern
);
CREATE UNIQUE INDEX IF NOT EXISTS signals_dedup_idx
  ON signals (client_id, session_id, kind, pattern);

-- M5/M11: crash-consistent file-op journal (shared by ingest + lint).
CREATE TABLE IF NOT EXISTS file_ops_journal (
  op_id      TEXT PRIMARY KEY,     -- deterministic hash (ingest) or lint+ts+hash
  source     TEXT NOT NULL,        -- ingest | lint
  ops_json   TEXT NOT NULL,        -- full op list
  state      TEXT NOT NULL DEFAULT 'pending',  -- pending | committed
  created_at INTEGER NOT NULL      -- ms
);

-- M8: optional vector embeddings (sqlite-vec is loaded at runtime, soft dep).
CREATE TABLE IF NOT EXISTS page_embeddings (
  page_id   TEXT PRIMARY KEY,   -- wiki relative path
  vector    BLOB NOT NULL,      -- f32 little-endian
  provider  TEXT NOT NULL,
  model     TEXT NOT NULL,
  dim       INTEGER NOT NULL
);

-- M10: projection manifest for idempotency + reclamation.
CREATE TABLE IF NOT EXISTS projections (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  client_id      TEXT NOT NULL,
  project        TEXT,             -- null = global
  target_file    TEXT NOT NULL,
  content_hash   TEXT NOT NULL,
  signal_pattern TEXT,             -- for improvement re-eval
  projected_at   INTEGER NOT NULL  -- ms
);
CREATE INDEX IF NOT EXISTS projections_target_idx ON projections (target_file);

-- M11: improvement re-eval markers (not written into wiki body).
CREATE TABLE IF NOT EXISTS reeval (
  page_path   TEXT PRIMARY KEY,
  marker      TEXT NOT NULL,   -- improved | unchanged | regressed
  evaluated_at INTEGER NOT NULL
);

-- M7: FTS5 full-text index over wiki pages (derived; rebuildable).
CREATE VIRTUAL TABLE IF NOT EXISTS pages_fts USING fts5(path, body);

-- Spec A: 第一级方向/关键词缓存（方向提炼 LLM 后即写，尚无 body）。
CREATE TABLE IF NOT EXISTS projection_direction_cache (
  target     TEXT PRIMARY KEY,   -- 项目 root 路径（全局无方向阶段）
  docs_hash  TEXT NOT NULL,      -- 剥离受控区块后的 project_docs_hash
  direction  TEXT NOT NULL,
  keywords   TEXT NOT NULL,      -- JSON 数组
  updated_at INTEGER NOT NULL
);
-- Spec A: 第二级投影正文缓存（浓缩 LLM / 全局 digest 提炼后写）。
CREATE TABLE IF NOT EXISTS projection_body_cache (
  target     TEXT PRIMARY KEY,   -- 全局固定键 'global'；项目 root 路径
  docs_hash  TEXT NOT NULL,      -- 全局=素材 material_hash；项目=project_docs_hash
  hits_hash  TEXT,               -- 命中页 body 哈希集合（全局 NULL）
  body       TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);

-- Spec A: 活跃项目追踪（cwd 采集，供项目投影候选 + 超期回收）。
CREATE TABLE IF NOT EXISTS active_projects (
  root          TEXT PRIMARY KEY,   -- 确认过的项目根绝对路径
  kind          TEXT NOT NULL,
  first_seen_ms INTEGER NOT NULL,
  last_seen_ms  INTEGER NOT NULL
);
