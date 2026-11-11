//! Binário `mystmusic`: UM processo, UMA instância (myst1 ou myst2 via `MYST_ID`).
//!
//! O systemd sobe dois serviços (um por `.env`); cada um roda este binário.
//! Shutdown limpo em `SIGINT`/`SIGTERM`: o processo encerra e o systemd
//! reinicia (sem pm2; `botmorreu` = exit, Fase 5).

use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use tracing::info;

use mystmusic::config::{BotConfig, BotId};
use mystmusic::db::Db;
use mystmusic::discord::{bot_id_from_env, run_client};
use mystmusic::state::PlaybackState;

#[tokio::main]
async fn main() -> Result<()> {
    let boot = Instant::now();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mystmusic=info,songbird=warn,serenity=warn".into()),
        )
        .init();

    // `.env` da instância: caminho via DOTENV_FILE ou `.env` do cwd.
    let dotenv_path = std::env::var("DOTENV_FILE").unwrap_or_else(|_| ".env".to_string());
    let _ = dotenvy::from_path(&dotenv_path);

    let bot: BotId = bot_id_from_env();
    let cfg = BotConfig::from_env(bot)?;
    info!(
        bot = cfg.bot.name(),
        prefix = %cfg.prefix,
        slash = cfg.enable_slash,
        db = %cfg.database_path,
        "[perf] boot: config carregada em {:?}",
        boot.elapsed()
    );

    let db = Db::open(&PathBuf::from(&cfg.database_path))?;
    info!(
        "[perf] boot: banco pronto em {:?} (tabelas={})",
        boot.elapsed(),
        db.table_count().await?
    );
    drop(db); // Fase 0: só prova o schema; Fase 4 usa de verdade.

    let state = PlaybackState::new();
    run_client(cfg, state).await
}
