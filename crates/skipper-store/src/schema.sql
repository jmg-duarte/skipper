CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS nodes (
    symbol        TEXT PRIMARY KEY,
    kind          INTEGER NOT NULL,
    name          TEXT NOT NULL,
    file          TEXT NOT NULL,
    start_line    INTEGER NOT NULL,
    start_col     INTEGER NOT NULL,
    end_line      INTEGER NOT NULL,
    end_col       INTEGER NOT NULL,
    signature     TEXT,
    documentation TEXT,
    indexer       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS nodes_file ON nodes(file);
CREATE INDEX IF NOT EXISTS nodes_kind ON nodes(kind);

CREATE TABLE IF NOT EXISTS edges (
    src   TEXT NOT NULL,
    dst   TEXT NOT NULL,
    kind  INTEGER NOT NULL,
    file  TEXT NOT NULL DEFAULT '',
    line  INTEGER NOT NULL DEFAULT -1,
    PRIMARY KEY (src, dst, kind, file, line)
);
CREATE INDEX IF NOT EXISTS edges_dst ON edges(dst, kind);
CREATE INDEX IF NOT EXISTS edges_src ON edges(src, kind);

CREATE VIRTUAL TABLE IF NOT EXISTS nodes_fts USING fts5(
    name,
    signature,
    documentation,
    content='nodes',
    content_rowid='rowid'
);

CREATE TRIGGER IF NOT EXISTS nodes_fts_insert AFTER INSERT ON nodes BEGIN
    INSERT INTO nodes_fts(rowid, name, signature, documentation)
    VALUES (new.rowid, new.name, new.signature, new.documentation);
END;

CREATE TRIGGER IF NOT EXISTS nodes_fts_delete AFTER DELETE ON nodes BEGIN
    INSERT INTO nodes_fts(nodes_fts, rowid, name, signature, documentation)
    VALUES ('delete', old.rowid, old.name, old.signature, old.documentation);
END;

CREATE TRIGGER IF NOT EXISTS nodes_fts_update AFTER UPDATE ON nodes BEGIN
    INSERT INTO nodes_fts(nodes_fts, rowid, name, signature, documentation)
    VALUES ('delete', old.rowid, old.name, old.signature, old.documentation);
    INSERT INTO nodes_fts(rowid, name, signature, documentation)
    VALUES (new.rowid, new.name, new.signature, new.documentation);
END;

-- Per-run telemetry. The most-recent run is also mirrored into `meta` under
-- the key `metrics.last_run` for one-row fast lookup; this table keeps a
-- short window (trimmed to 20 by `Store::record_run`) for trend display.
CREATE TABLE IF NOT EXISTS index_runs (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    finished_at  TEXT NOT NULL,
    metrics_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS index_runs_finished_at ON index_runs(finished_at DESC);
