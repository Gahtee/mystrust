//! Configuração por instância via `.env`.
//!
//! Só nomes de variáveis vivem no repositório (`.env.myst1.example`,
//! `.env.myst2.example`). Valores (tokens, IDs) ficam no `.env.<id>` local, fora do git.

use std::env;

use anyhow::{Context, Result};

/// Identidade de uma instância do bot (`myst1` ou `myst2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BotId {
    Myst1,
    Myst2,
}

impl BotId {
    /// Nome canônico da instância (usado em logs e no estado por (bot, servidor)).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Myst1 => "myst1",
            Self::Myst2 => "myst2",
        }
    }
}

/// Configuração carregada do `.env` de UMA instância.
#[derive(Debug, Clone)]
pub struct BotConfig {
    pub bot: BotId,
    pub token: String,
    pub client_id: u64,
    pub prefix: char,
    pub enable_slash: bool,
    pub guilds: Vec<u64>,
    pub owner_ids: Vec<u64>,
    pub database_path: String,
}

fn parse_id_list(raw: &str) -> Vec<u64> {
    raw.split([',', ' ', ';'])
        .filter_map(|s| s.trim().parse::<u64>().ok())
        .collect()
}

impl BotConfig {
    /// Carrega a config do ambiente. `bot` distingue myst1/myst2.
    ///
    /// # Errors
    /// Retorna erro se variáveis obrigatórias faltarem ou forem inválidas.
    pub fn from_env(bot: BotId) -> Result<Self> {
        let get =
            |key: &str| env::var(key).with_context(|| format!("variável {key} ausente no .env"));
        let client_id: u64 = get("CLIENT")?.parse().context("CLIENT inválido")?;
        let prefix_raw = get("PREFIX")?;
        let prefix = prefix_raw
            .chars()
            .next()
            .context("PREFIX vazio (esperado um caractere, ex. `!` ou `.`)")?;
        let enable_slash = env::var("ENABLE_SLASH")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        Ok(Self {
            bot,
            token: get("TOKEN")?,
            client_id,
            prefix,
            enable_slash,
            guilds: env::var("GUILDS")
                .map(|v| parse_id_list(&v))
                .unwrap_or_default(),
            owner_ids: env::var("OWNER_IDS")
                .map(|v| parse_id_list(&v))
                .unwrap_or_default(),
            database_path: env::var("DATABASE_PATH")
                .unwrap_or_else(|_| "db/mystmusic.db".to_string()),
        })
    }
}
