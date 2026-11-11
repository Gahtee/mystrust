//! Roteador de prefixo e ciclo de vida dos dois clientes Discord.
//!
//! Cada instância tem UM prefixo (`!` no myst1, `.` no myst2); internamente
//! ambos normalizam para a mesma lista de comandos. Slash só no myst1
//! (Fase 5); aqui só o `ping` de teste da Fase 0.

use std::time::Instant;

use anyhow::Result;
use serenity::async_trait;
use serenity::client::Context;
use serenity::model::channel::Message;
use serenity::model::gateway::{GatewayIntents, Ready};
use serenity::prelude::{EventHandler, TypeMapKey};
use songbird::serenity::SerenityInit;
use tracing::{info, warn};

use crate::config::{BotConfig, BotId};
use crate::state::PlaybackState;

/// Instante de boot, para o `[perf]` do `ping`.
pub struct BootInstant(pub Instant);

impl TypeMapKey for BootInstant {
    type Value = Instant;
}

/// Config da instância dentro do TypeMap (o handler precisa do prefixo).
pub struct InstanceConfig(pub BotConfig);

impl TypeMapKey for InstanceConfig {
    type Value = BotConfig;
}

struct Handler {
    bot: BotId,
    prefix: char,
    #[allow(dead_code)]
    state: PlaybackState,
}

impl Handler {
    /// Responde `ping`/`pong`. Retorna `true` se a mensagem era um comando
    /// conhecido (mesmo que a execução falhe depois).
    async fn handle_command(&self, ctx: &Context, msg: &Message) -> bool {
        let content = msg.content.trim();
        // Prefixo + normalização: "!ping" e ".ping" viram "ping".
        let body = match content.strip_prefix(self.prefix) {
            Some(b) => b.trim(),
            None => return false,
        };
        let mut parts = body.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        match cmd.to_ascii_lowercase().as_str() {
            "ping" => {
                let now = Instant::now();
                let boot = {
                    let data = ctx.data.read().await;
                    *data.get::<BootInstant>().expect("BootInstant no TypeMap")
                };
                let uptime = now.saturating_duration_since(boot).as_secs();
                info!(
                    bot = self.bot.name(),
                    user = %msg.author.name,
                    "[perf] comando recebido: ping"
                );
                let text = format!("🏓 pong ({}, uptime {}s)", self.bot.name(), uptime);
                if let Err(e) = msg.channel_id.say(&ctx.http, text).await {
                    warn!(bot = self.bot.name(), "falha ao responder ping: {e:?}");
                }
                true
            }
            _ => false,
        }
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        info!(bot = self.bot.name(), user = %ready.user.name, "online");
    }

    async fn message(&self, ctx: Context, msg: Message) {
        if msg.author.bot {
            return;
        }
        self.handle_command(&ctx, &msg).await;
    }
}

/// Sobe UM cliente Discord para a instância dada. Roda até `SIGINT/SIGTERM`
/// (o chamador instala o shutdown; aqui é `start()` bloqueante).
///
/// # Errors
/// Retorna erro se o cliente não puder ser criado ou cair na conexão inicial.
pub async fn run_client(cfg: BotConfig, state: PlaybackState) -> Result<()> {
    let started_at = Instant::now();
    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT
        | GatewayIntents::GUILD_VOICE_STATES;
    let handler = Handler {
        bot: cfg.bot,
        prefix: cfg.prefix,
        state,
    };
    let mut client = serenity::Client::builder(&cfg.token, intents)
        .event_handler(handler)
        .register_songbird()
        .type_map_insert::<BootInstant>(started_at)
        .type_map_insert::<InstanceConfig>(cfg.clone())
        .await?;
    info!(bot = cfg.bot.name(), prefix = %cfg.prefix, "conectando…");
    client.start().await?;
    Ok(())
}

/// Qual instância rodar neste processo: `MYST_ID=myst1|myst2` (padrão myst1).
#[must_use]
pub fn bot_id_from_env() -> BotId {
    match std::env::var("MYST_ID").as_deref() {
        Ok("myst2") => BotId::Myst2,
        _ => BotId::Myst1,
    }
}

/// Par (bot, prefixo) esperado — usado no teste de fumaça sem rede.
#[must_use]
pub const fn expected_prefix(bot: BotId) -> char {
    match bot {
        BotId::Myst1 => '!',
        BotId::Myst2 => '.',
    }
}
