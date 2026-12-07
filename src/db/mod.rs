//! Acesso ao SQLite via thread dedicada (padrão actor).
//!
//! Uma única conexão `rusqlite` pertence a um thread próprio; o resto do
//! processo envia comandos por canal e recebe o resultado por `oneshot`.
//! O runtime async nunca bloqueia em I/O do banco.
//!
//! Compatível com os DBs do bot JS (mesmas tabelas/colunas; índice extra em
//! `play_logs(guild_id, created_at)` para a purga de 365 dias).

use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::thread;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use tokio::sync::oneshot;
use tracing::{error, info};

const SCHEMA: &str = include_str!("schema.sql");

#[derive(Debug, Clone)]
pub struct PlayLog {
    pub guild_id: String,
    pub requested_by: Option<String>,
    pub query: String,
    pub resolved_title: Option<String>,
    pub status: String,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HistoryRow {
    pub resolved_title: Option<String>,
    pub requested_by: Option<String>,
    pub created_at: String,
    pub query: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PlaylistRow {
    pub name: String,
    pub total_tracks: i64,
}

#[derive(Debug, Clone)]
pub struct PlaylistTrackRow {
    pub position: i64,
    pub title: String,
    pub url: String,
    pub thumbnail: Option<String>,
    pub uploader: Option<String>,
    pub duration: Option<f64>,
}

#[allow(clippy::type_complexity)]
enum DbCommand {
    /// Conta quantas das 3 tabelas esperadas existem (health-check do schema).
    TableCount(oneshot::Sender<Result<i64>>),
    InsertPlayLog {
        log: PlayLog,
        reply: oneshot::Sender<Result<()>>,
    },
    History {
        guild_id: String,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<HistoryRow>>>,
    },
    PlaylistCreate {
        user_id: String,
        name: String,
        reply: oneshot::Sender<Result<&'static str>>,
    },
    PlaylistDelete {
        user_id: String,
        name: String,
        reply: oneshot::Sender<Result<bool>>,
    },
    PlaylistRename {
        user_id: String,
        old: String,
        new: String,
        reply: oneshot::Sender<Result<&'static str>>,
    },
    PlaylistsList {
        user_id: String,
        reply: oneshot::Sender<Result<Vec<PlaylistRow>>>,
    },
    PlaylistsListServer {
        reply: oneshot::Sender<Result<Vec<(String, Vec<PlaylistRow>)>>>,
    },
    PlaylistGetTracks {
        user_id: String,
        name: String,
        reply: oneshot::Sender<Result<Option<Vec<PlaylistTrackRow>>>>,
    },
    PlaylistAddTrack {
        user_id: String,
        name: String,
        track: PlaylistTrackRow,
        reply: oneshot::Sender<Result<&'static str>>,
    },
    PlaylistRemoveTrack {
        user_id: String,
        name: String,
        pos: i64,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
    PlaylistMoveTrack {
        user_id: String,
        name: String,
        from: i64,
        to: i64,
        reply: oneshot::Sender<Result<&'static str>>,
    },
}

/// Handle do banco. `Clone` para partilhar entre as duas instâncias do bot.
#[derive(Debug, Clone)]
pub struct Db {
    tx: Sender<DbCommand>,
    /// JoinHandle do ator (compartilhado; usado só em teste para join real).
    #[allow(dead_code)]
    handle: std::sync::Arc<std::sync::Mutex<Option<thread::JoinHandle<()>>>>,
}

impl Db {
    /// Abre (ou cria) o banco em `path` e sobe o thread actor.
    ///
    /// # Errors
    /// Retorna erro se o arquivo não puder ser aberto ou o schema falhar.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("criar diretório do banco: {}", parent.display()))?;
            }
        }
        let (tx, rx) = mpsc::channel::<DbCommand>();
        let path = path.to_path_buf();
        // `ready` propaga erro de abertura/schema antes de devolver o handle.
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let handle = thread::Builder::new()
            .name("mystmusic-db".to_string())
            .spawn(move || {
                let conn = match Connection::open(&path) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ =
                            ready_tx.send(Err(anyhow::anyhow!("abrir {}: {e}", path.display())));
                        return;
                    }
                };
                if let Err(e) = conn.execute_batch(SCHEMA) {
                    let _ = ready_tx.send(Err(anyhow::anyhow!("aplicar schema: {e}")));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                info!(db = %path.display(), "[perf] banco pronto (WAL, busy_timeout 5s)");
                for cmd in rx {
                    match cmd {
                        DbCommand::TableCount(reply) => {
                            let out: Result<i64> = (|| {
                                let n: i64 = conn.query_row(
                                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
                                     AND name IN ('play_logs','playlists','playlist_tracks')",
                                    [],
                                    |r| r.get(0),
                                )?;
                                Ok(n)
                            })();
                            if reply.send(out).is_err() {
                                error!("db: chamador desistiu da resposta (TableCount)");
                            }
                        }
                        DbCommand::InsertPlayLog { log, reply } => {
                            let out = conn
                                .execute(
                                    "INSERT INTO play_logs (guild_id, requested_by, query, resolved_title, status, error_message) \
                                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                                    params![
                                        log.guild_id,
                                        log.requested_by,
                                        log.query,
                                        log.resolved_title,
                                        log.status,
                                        log.error_message
                                    ],
                                )
                                .map(|_| ())
                                .context("inserir play_log");
                            if reply.send(out).is_err() {
                                error!("db: chamador desistiu da resposta (InsertPlayLog)");
                            }
                        }
                        DbCommand::History { guild_id, limit, reply } => {
                            let out: Result<Vec<HistoryRow>> = (|| {
                                let mut stmt = conn.prepare(
                                    "SELECT resolved_title, requested_by, created_at, query \
                                     FROM play_logs WHERE guild_id = ?1 AND status IN ('STARTED','SUCCESS') \
                                     ORDER BY id DESC LIMIT ?2",
                                )?;
                                let rows = stmt
                                    .query_map(params![guild_id, limit as i64], |r| {
                                        Ok(HistoryRow {
                                            resolved_title: r.get(0)?,
                                            requested_by: r.get(1)?,
                                            created_at: r.get(2)?,
                                            query: r.get(3)?,
                                        })
                                    })?
                                    .collect::<std::result::Result<Vec<_>, _>>()?;
                                Ok(rows)
                            })();
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistCreate { user_id, name, reply } => {
                            let out = {
                                let res = conn.execute("INSERT INTO playlists (user_id, name) VALUES (?1, ?2)", params![user_id, name]);
                                match res {
                                    Ok(_) => Ok("criado"),
                                    Err(e) if e.to_string().contains("UNIQUE") => Ok("existe"),
                                    Err(e) => Err(e.into()),
                                }
                            };
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistDelete { user_id, name, reply } => {
                            let out = conn.execute("DELETE FROM playlists WHERE user_id=?1 AND name=?2", params![user_id, name]).map(|n| n > 0).context("excluir playlist");
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistRename { user_id, old, new, reply } => {
                            let out = match conn.execute("UPDATE playlists SET name=?1 WHERE user_id=?2 AND name=?3", params![new, user_id, old]) {
                                Ok(n) if n > 0 => Ok("sucesso"),
                                Ok(_) => Ok("nao_encontrada"),
                                Err(e) if e.to_string().contains("UNIQUE") => Ok("duplicado"),
                                Err(e) => Err(e.into()),
                            };
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistsList { user_id, reply } => {
                            let out: Result<Vec<PlaylistRow>> = (|| {
                                let mut stmt = conn.prepare("SELECT p.name, COUNT(t.id) FROM playlists p LEFT JOIN playlist_tracks t ON p.id=t.playlist_id WHERE p.user_id=?1 GROUP BY p.id ORDER BY p.name ASC")?;
                                let rows = stmt.query_map(params![user_id], |r| Ok(PlaylistRow { name: r.get(0)?, total_tracks: r.get(1)? }))?.collect::<std::result::Result<Vec<_>, _>>()?;
                                Ok(rows)
                            })();
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistsListServer { reply } => {
                            let out: Result<Vec<(String, Vec<PlaylistRow>)>> = (|| {
                                let mut stmt = conn.prepare("SELECT p.user_id, p.name, COUNT(t.id) FROM playlists p LEFT JOIN playlist_tracks t ON p.id=t.playlist_id GROUP BY p.id ORDER BY p.user_id, p.name ASC")?;
                                let mut map: std::collections::BTreeMap<String, Vec<PlaylistRow>> = std::collections::BTreeMap::new();
                                for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, PlaylistRow { name: r.get(1)?, total_tracks: r.get(2)? })))? {
                                    let (uid, pr) = row?;
                                    map.entry(uid).or_default().push(pr);
                                }
                                Ok(map.into_iter().collect())
                            })();
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistGetTracks { user_id, name, reply } => {
                            let out: Result<Option<Vec<PlaylistTrackRow>>> = (|| {
                                let pid: Option<i64> = conn.query_row("SELECT id FROM playlists WHERE user_id=?1 AND name=?2", params![user_id, name], |r| r.get(0)).ok();
                                let Some(pid) = pid else { return Ok(None); };
                                let mut stmt = conn.prepare("SELECT position,title,url,thumbnail,uploader,duration FROM playlist_tracks WHERE playlist_id=?1 ORDER BY position ASC")?;
                                let rows = stmt.query_map(params![pid], |r| Ok(PlaylistTrackRow { position: r.get(0)?, title: r.get(1)?, url: r.get(2)?, thumbnail: r.get(3)?, uploader: r.get(4)?, duration: r.get(5)? }))?.collect::<std::result::Result<Vec<_>, _>>()?;
                                Ok(Some(rows))
                            })();
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistAddTrack { user_id, name, track, reply } => {
                            let out: Result<&'static str> = (|| {
                                let pid: Option<i64> = conn.query_row("SELECT id FROM playlists WHERE user_id=?1 AND name=?2", params![user_id, name], |r| r.get(0)).ok();
                                let Some(pid) = pid else { return Ok("playlist_nao_encontrada"); };
                                let exists: i64 = conn.query_row("SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id=?1 AND url=?2", params![pid, track.url], |r| r.get(0))?;
                                if exists > 0 { return Ok("ja_existe"); }
                                let max_pos: i64 = conn.query_row("SELECT COALESCE(MAX(position),0) FROM playlist_tracks WHERE playlist_id=?1", params![pid], |r| r.get(0))?;
                                conn.execute("INSERT INTO playlist_tracks (playlist_id,title,url,thumbnail,uploader,duration,position) VALUES (?1,?2,?3,?4,?5,?6,?7)", params![pid, track.title, track.url, track.thumbnail, track.uploader, track.duration, max_pos + 1])?;
                                Ok("adicionado")
                            })();
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistRemoveTrack { user_id, name, pos, reply } => {
                            let out: Result<Option<String>> = (|| {
                                let pid: Option<i64> = conn.query_row("SELECT id FROM playlists WHERE user_id=?1 AND name=?2", params![user_id, name], |r| r.get(0)).ok();
                                let Some(pid) = pid else { return Ok(None); };
                                let title: Option<String> = conn.query_row("SELECT title FROM playlist_tracks WHERE playlist_id=?1 AND position=?2", params![pid, pos], |r| r.get(0)).ok();
                                let Some(title) = title else { return Ok(Some("__POSICAO_INVALIDA__".into())); };
                                conn.execute("DELETE FROM playlist_tracks WHERE playlist_id=?1 AND position=?2", params![pid, pos])?;
                                conn.execute("UPDATE playlist_tracks SET position=position-1 WHERE playlist_id=?1 AND position>?2", params![pid, pos])?;
                                Ok(Some(title))
                            })();
                            let _ = reply.send(out);
                        }
                        DbCommand::PlaylistMoveTrack { user_id, name, from, to, reply } => {
                            let out: Result<&'static str> = (|| {
                                let pid: Option<i64> = conn.query_row("SELECT id FROM playlists WHERE user_id=?1 AND name=?2", params![user_id, name], |r| r.get(0)).ok();
                                let Some(pid) = pid else { return Ok("playlist_nao_encontrada"); };
                                let total: i64 = conn.query_row("SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id=?1", params![pid], |r| r.get(0))?;
                                if from < 1 || to < 1 || from > total || to > total { return Ok("fora_dos_limites"); }
                                if from == to { return Ok("mesma_posicao"); }
                                let tx = conn.unchecked_transaction()?;
                                tx.execute("UPDATE playlist_tracks SET position=-1 WHERE playlist_id=?1 AND position=?2", params![pid, from])?;
                                if from > to {
                                    tx.execute("UPDATE playlist_tracks SET position=position+1 WHERE playlist_id=?1 AND position>=?2 AND position<?3", params![pid, to, from])?;
                                } else {
                                    tx.execute("UPDATE playlist_tracks SET position=position-1 WHERE playlist_id=?1 AND position>?2 AND position<=?3", params![pid, from, to])?;
                                }
                                tx.execute("UPDATE playlist_tracks SET position=?1 WHERE playlist_id=?2 AND position=-1", params![to, pid])?;
                                tx.commit()?;
                                Ok("sucesso")
                            })();
                            let _ = reply.send(out);
                        }
                    }
                }
            })
            .context("spawn do thread do banco")?;
        ready_rx
            .recv()
            .context("thread do banco morreu na inicialização")??;
        Ok(Self {
            tx,
            handle: std::sync::Arc::new(std::sync::Mutex::new(Some(handle))),
        })
    }

    /// Item 1 (teste): dropa o sender e espera o ator encerrar (join real),
    /// sem dormir. Consome `self` — use quando não houver outros clones.
    #[cfg(test)]
    pub fn join_actor(self) {
        drop(self.tx);
        let h = self.handle.lock().unwrap().take();
        if let Some(h) = h {
            let _ = h.join();
        }
    }

    /// Quantas das 3 tabelas esperadas existem. Deve ser 3.
    ///
    /// # Errors
    /// Retorna erro se o actor não responder.
    pub async fn table_count(&self) -> Result<i64> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::TableCount(reply_tx))
            .context("enviar TableCount ao thread do banco")?;
        reply_rx.await.context("thread do banco encerrou")?
    }

    /// Registra uma reprodução no `play_logs` (best-effort no chamador).
    pub async fn log_play(&self, log: PlayLog) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::InsertPlayLog {
                log,
                reply: reply_tx,
            })
            .context("enviar InsertPlayLog ao thread do banco")?;
        reply_rx.await.context("thread do banco encerrou")?
    }

    /// Últimas faixas com status SUCCESS no servidor.
    pub async fn history(&self, guild_id: &str, limit: usize) -> Result<Vec<HistoryRow>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::History {
                guild_id: guild_id.to_string(),
                limit,
                reply: reply_tx,
            })
            .context("enviar History ao thread do banco")?;
        reply_rx.await.context("thread do banco encerrou")?
    }

    pub async fn playlist_create(&self, user_id: &str, name: &str) -> Result<&'static str> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistCreate {
                user_id: user_id.into(),
                name: name.into(),
                reply: tx,
            })
            .context("db playlist_create")?;
        rx.await.context("db encerrou")?
    }
    pub async fn playlist_delete(&self, user_id: &str, name: &str) -> Result<bool> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistDelete {
                user_id: user_id.into(),
                name: name.into(),
                reply: tx,
            })
            .context("db playlist_delete")?;
        rx.await.context("db encerrou")?
    }
    pub async fn playlist_rename(
        &self,
        user_id: &str,
        old: &str,
        new: &str,
    ) -> Result<&'static str> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistRename {
                user_id: user_id.into(),
                old: old.into(),
                new: new.into(),
                reply: tx,
            })
            .context("db playlist_rename")?;
        rx.await.context("db encerrou")?
    }
    pub async fn playlists_list(&self, user_id: &str) -> Result<Vec<PlaylistRow>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistsList {
                user_id: user_id.into(),
                reply: tx,
            })
            .context("db playlists_list")?;
        rx.await.context("db encerrou")?
    }
    pub async fn playlists_list_server(&self) -> Result<Vec<(String, Vec<PlaylistRow>)>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistsListServer { reply: tx })
            .context("db playlists_list_server")?;
        rx.await.context("db encerrou")?
    }
    pub async fn playlist_get_tracks(
        &self,
        user_id: &str,
        name: &str,
    ) -> Result<Option<Vec<PlaylistTrackRow>>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistGetTracks {
                user_id: user_id.into(),
                name: name.into(),
                reply: tx,
            })
            .context("db playlist_get_tracks")?;
        rx.await.context("db encerrou")?
    }
    pub async fn playlist_add_track(
        &self,
        user_id: &str,
        name: &str,
        track: PlaylistTrackRow,
    ) -> Result<&'static str> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistAddTrack {
                user_id: user_id.into(),
                name: name.into(),
                track,
                reply: tx,
            })
            .context("db playlist_add_track")?;
        rx.await.context("db encerrou")?
    }
    pub async fn playlist_remove_track(
        &self,
        user_id: &str,
        name: &str,
        pos: i64,
    ) -> Result<Option<String>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistRemoveTrack {
                user_id: user_id.into(),
                name: name.into(),
                pos,
                reply: tx,
            })
            .context("db playlist_remove_track")?;
        rx.await.context("db encerrou")?
    }
    pub async fn playlist_move_track(
        &self,
        user_id: &str,
        name: &str,
        from: i64,
        to: i64,
    ) -> Result<&'static str> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCommand::PlaylistMoveTrack {
                user_id: user_id.into(),
                name: name.into(),
                from,
                to,
                reply: tx,
            })
            .context("db playlist_move_track")?;
        rx.await.context("db encerrou")?
    }
}

// Shutdown implícito: quando todos os clones de Db caem, o canal fecha e o
// actor encerra. Não enviar Shutdown em cada drop — isso mataria clones vivos.

#[cfg(test)]
mod tests {
    use super::*;

    /// Diretório temporário único por teste (nanos) — evita colisão entre
    /// testes paralelos e entre execuções (item 9 do ANALISE.md).
    fn unique_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("mystmusic-{tag}-{nanos}"))
    }

    #[tokio::test]
    async fn schema_creates_three_tables() {
        let dir = unique_dir("schema");
        let db = Db::open(&dir.join("t.db")).unwrap();
        assert_eq!(db.table_count().await.unwrap(), 3);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn reopens_existing_db_without_reset() {
        let dir = unique_dir("reopen");
        let p = dir.join("t.db");
        {
            let _db = Db::open(&p).unwrap();
            // Espera o ator encerrar de verdade (join) antes de reabrir.
            _db.join_actor();
        }
        let db = Db::open(&p).unwrap();
        assert_eq!(db.table_count().await.unwrap(), 3);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn play_log_round_trip() {
        let dir = unique_dir("roundtrip");
        let db = Db::open(&dir.join("t.db")).unwrap();
        db.log_play(PlayLog {
            guild_id: "1".into(),
            requested_by: Some("u1".into()),
            query: "never gonna".into(),
            resolved_title: Some("Never Gonna Give You Up".into()),
            status: "SUCCESS".into(),
            error_message: None,
        })
        .await
        .unwrap();
        let rows = db.history("1", 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].resolved_title.as_deref(),
            Some("Never Gonna Give You Up")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn history_includes_started_and_success_excludes_failed() {
        let dir = unique_dir("history");
        let db = Db::open(&dir.join("t.db")).unwrap();
        for (q, st) in [
            ("started", "STARTED"),
            ("success", "SUCCESS"),
            ("failed", "FAILED"),
        ] {
            db.log_play(PlayLog {
                guild_id: "1".into(),
                requested_by: Some("u1".into()),
                query: q.into(),
                resolved_title: Some(q.into()),
                status: st.into(),
                error_message: None,
            })
            .await
            .unwrap();
        }
        let rows = db.history("1", 10).await.unwrap();
        let titles: Vec<_> = rows
            .iter()
            .filter_map(|r| r.resolved_title.as_deref())
            .collect();
        assert!(
            titles.contains(&"started"),
            "STARTED deve aparecer: {titles:?}"
        );
        assert!(
            titles.contains(&"success"),
            "SUCCESS deve aparecer: {titles:?}"
        );
        assert!(
            !titles.contains(&"failed"),
            "FAILED não deve aparecer: {titles:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
