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
use rusqlite::Connection;
use tokio::sync::oneshot;
use tracing::{error, info};

const SCHEMA: &str = include_str!("schema.sql");

enum DbCommand {
    /// Conta quantas das 3 tabelas esperadas existem (health-check do schema).
    TableCount(oneshot::Sender<Result<i64>>),
    Shutdown,
}

/// Handle do banco. `Clone` para partilhar entre as duas instâncias do bot.
#[derive(Debug, Clone)]
pub struct Db {
    tx: Sender<DbCommand>,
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
        thread::Builder::new()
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
                        DbCommand::Shutdown => break,
                    }
                }
            })
            .context("spawn do thread do banco")?;
        ready_rx
            .recv()
            .context("thread do banco morreu na inicialização")??;
        Ok(Self { tx })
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
}

impl Drop for Db {
    fn drop(&mut self) {
        // Último clone derruba o actor; erro aqui é benigno (processo saindo).
        let _ = self.tx.send(DbCommand::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn schema_creates_three_tables() {
        let dir = std::env::temp_dir().join(format!("mystmusic-test-{}", std::process::id()));
        let db = Db::open(&dir.join("t.db")).unwrap();
        assert_eq!(db.table_count().await.unwrap(), 3);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn reopens_existing_db_without_reset() {
        let dir = std::env::temp_dir().join(format!("mystmusic-test2-{}", std::process::id()));
        let p = dir.join("t.db");
        {
            let _db = Db::open(&p).unwrap();
        }
        let db = Db::open(&p).unwrap();
        assert_eq!(db.table_count().await.unwrap(), 3);
        std::fs::remove_dir_all(&dir).ok();
    }
}
