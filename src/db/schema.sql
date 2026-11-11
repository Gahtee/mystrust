-- MystMusic — schema SQLite (Fase 0).
-- Mesmas tabelas do bot JS (db/play_logs.sql + db/playlist.sql), com índices.
-- Playlists "Curtidas" do banco antigo: tratadas como comuns (renomeáveis/excluíveis).

PRAGMA journal_mode = WAL;
PRAGMA busy_timeout = 5000;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS play_logs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    guild_id TEXT,
    requested_by TEXT,
    query TEXT,
    resolved_title TEXT,
    status TEXT,
    error_message TEXT,
    created_at DATETIME DEFAULT (datetime('now', 'localtime'))
);

CREATE TABLE IF NOT EXISTS playlists (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    created_at DATETIME DEFAULT (datetime('now', 'localtime')),
    UNIQUE(user_id, name)
);

CREATE TABLE IF NOT EXISTS playlist_tracks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    playlist_id INTEGER NOT NULL,
    title TEXT NOT NULL,
    url TEXT NOT NULL,
    thumbnail TEXT,
    uploader TEXT,
    duration INTEGER,
    position INTEGER NOT NULL,
    added_at DATETIME DEFAULT (datetime('now', 'localtime')),
    FOREIGN KEY (playlist_id) REFERENCES playlists(id) ON DELETE CASCADE
);

-- Histórico por servidor (purga diária de 365 dias na Fase 4).
CREATE INDEX IF NOT EXISTS idx_play_logs_guild_created
    ON play_logs (guild_id, created_at);

CREATE INDEX IF NOT EXISTS idx_playlist_tracks_playlist_position
    ON playlist_tracks (playlist_id, position);

CREATE INDEX IF NOT EXISTS idx_playlists_user_name
    ON playlists (user_id, name);
