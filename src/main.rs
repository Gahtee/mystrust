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

fn print_help() {
    eprintln!(
        "mystmusic\n\n\
         Uso:\n  \
         mystmusic                    inicia o bot\n  \
         mystmusic deploy-slash       registra slash commands nas GUILDS do .env\n  \
         mystmusic clear-slash        remove slash commands das GUILDS + globais\n\n\
         Env: DOTENV_FILE, MYST_ID=myst1|myst2\n\
         Scripts: scripts/deploy.sh, scripts/deploy-slash.sh, scripts/update-yt-dlp.sh, scripts/install-systemd.sh"
    );
}

#[tokio::main]
async fn main() -> Result<()> {
    let boot = Instant::now();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mystmusic=info,songbird=warn,serenity=warn".into()),
        )
        .init();

    let dotenv_path = std::env::var("DOTENV_FILE").unwrap_or_else(|_| ".env".to_string());
    let _ = dotenvy::from_path(&dotenv_path);

    let bot: BotId = bot_id_from_env();
    let cfg = BotConfig::from_env(bot)?;

    match std::env::args().nth(1).as_deref() {
        Some("deploy-slash") => return deploy_slash(cfg).await,
        Some("clear-slash") => return clear_slash(cfg).await,
        Some("-h" | "--help" | "help") => {
            print_help();
            return Ok(());
        }
        Some(other) => {
            eprintln!("comando desconhecido: {other}");
            print_help();
            std::process::exit(2);
        }
        None => {}
    }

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

    let state = PlaybackState::new();
    run_client(cfg, state, db).await
}

async fn deploy_slash(cfg: BotConfig) -> Result<()> {
    let http = serenity::http::Http::new(&cfg.token);
    http.set_application_id(cfg.client_id.into());
    mystmusic::slash::deploy(&http, &cfg).await
}

async fn clear_slash(cfg: BotConfig) -> Result<()> {
    let http = serenity::http::Http::new(&cfg.token);
    http.set_application_id(cfg.client_id.into());
    anyhow::ensure!(!cfg.guilds.is_empty(), "GUILDS vazio no .env");
    for gid in &cfg.guilds {
        let guild = serenity::model::id::GuildId::new(*gid);
        http.create_guild_commands(guild, &Vec::<serenity::builder::CreateCommand>::new())
            .await?;
        info!("limpos comandos da guild {gid}");
    }
    http.create_global_commands(&Vec::<serenity::builder::CreateCommand>::new())
        .await?;
    info!("limpos comandos globais");
    Ok(())
}
