//! Roteador de prefixo e ciclo de vida dos clientes Discord — Fase 1.
//!
//! Cada instância tem UM prefixo (`!` no myst1, `.` no myst2); internamente
//! ambos normalizam para a mesma lista de comandos. Comandos Fase 1:
//! `ping`, `play`, `skip`, `stop`, `pause`, `resume`, `queue`, `np`.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use serenity::async_trait;
use serenity::builder::EditMessage;
use serenity::client::Context;
use serenity::model::channel::Message;
use serenity::model::gateway::{GatewayIntents, Ready};
use serenity::model::id::{ChannelId, GuildId};
use serenity::model::voice::VoiceState;
use serenity::prelude::{EventHandler, TypeMapKey};
use songbird::serenity::SerenityInit;
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::config::{BotConfig, BotId};
use crate::player::{PlayOutcome, PlayerEngine};
use crate::state::PlaybackState;
use crate::voice::JoinError;

/// Instante de boot, para o `[perf]` do `ping`.
pub struct BootInstant(pub Instant);

impl TypeMapKey for BootInstant {
    type Value = Instant;
}

/// Motor partilhado no TypeMap (handler precisa chamar `play`/`skip`/…).
pub struct EngineKey;

impl TypeMapKey for EngineKey {
    type Value = Arc<PlayerEngine>;
}

/// Config da instância dentro do TypeMap (o handler precisa do prefixo).
pub struct InstanceConfig(pub BotConfig);

impl TypeMapKey for InstanceConfig {
    type Value = BotConfig;
}

struct Handler {
    bot: BotId,
    prefix: char,
    state: PlaybackState,
}

impl Handler {
    /// Extrai o corpo do comando se a mensagem começa com o prefixo.
    /// `"!ping x"` com prefixo `!` → `Some("ping x")`; `".ping"` → `None`.
    #[must_use]
    pub fn strip_prefix(prefix: char, content: &str) -> Option<&str> {
        content
            .trim()
            .strip_prefix(prefix)
            .map(str::trim)
            .filter(|b| !b.is_empty())
    }

    /// Normaliza `"!Ping"` → `"ping"` (primeira palavra, minúscula).
    #[must_use]
    pub fn command_name(body: &str) -> &str {
        body.split_whitespace().next().unwrap_or("")
    }

    fn engine(ctx: &Context) -> Arc<PlayerEngine> {
        ctx.data
            .try_read()
            .ok()
            .and_then(|d| d.get::<EngineKey>().cloned())
            .expect("PlayerEngine criado no ready")
    }

    /// Canal de voz do autor (via cache; `None` = fora de canal de voz).
    fn author_voice(
        ctx: &Context,
        guild_id: GuildId,
        user: serenity::model::id::UserId,
    ) -> Option<ChannelId> {
        ctx.cache
            .guild(guild_id)
            .and_then(|g| g.voice_states.get(&user).and_then(|v| v.channel_id))
    }

    /// Canal onde o bot está (via songbird; `None` = fora de canal).
    async fn bot_voice_channel(ctx: &Context, guild_id: GuildId) -> Option<ChannelId> {
        let sb = songbird::get(ctx).await?;
        let call = sb.get(guild_id)?;
        let guard = call.try_lock().ok()?;
        guard.current_channel().map(|sc| ChannelId::new(sc.0.get()))
    }

    async fn handle_command(&self, ctx: &Context, msg: &Message) -> bool {
        let Some(body) = Self::strip_prefix(self.prefix, &msg.content) else {
            return false;
        };
        let name = Self::command_name(body).to_ascii_lowercase();
        let args = body
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>()
            .join(" ");
        let engine = Self::engine(ctx);
        match name.as_str() {
            "ping" => {
                let boot = {
                    let data = ctx.data.read().await;
                    *data.get::<BootInstant>().expect("BootInstant no TypeMap")
                };
                info!(
                    bot = self.bot.name(),
                    user = %msg.author.name,
                    "[perf] comando recebido: ping"
                );
                let text = format!(
                    "🏓 pong ({}, uptime {}s)",
                    self.bot.name(),
                    Instant::now().saturating_duration_since(boot).as_secs()
                );
                if let Err(e) = msg.channel_id.say(&ctx.http, text).await {
                    warn!(bot = self.bot.name(), "falha ao responder ping: {e:?}");
                }
                true
            }
            "play" | "p" => {
                let Some(guild_id) = msg.guild_id else {
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, "❌ Use em um servidor.")
                        .await;
                    return true;
                };
                if args.is_empty() {
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, "❌ Diga o que tocar: `!play <link ou busca>`.")
                        .await;
                    return true;
                }
                let Some(vc) = Self::author_voice(ctx, guild_id, msg.author.id) else {
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, "❌ Entre num canal de voz primeiro.")
                        .await;
                    return true;
                };
                // Checagem de permissões/lotação ANTES do join.
                if let Err(JoinError { user_message }) =
                    crate::voice::check_voice_channel(ctx, self.bot, guild_id, vc).await
                {
                    let _ = msg.channel_id.say(&ctx.http, &user_message).await;
                    return true;
                }
                // Feedback imediato: a resolução leva ~11 s; sem isso o
                // usuário acha que o bot ignorou o comando.
                let searching = msg.channel_id.say(&ctx.http, "🔎 Buscando…").await.ok();
                match engine
                    .play(guild_id, vc, msg.channel_id, args, msg.author.name.clone())
                    .await
                {
                    Ok(PlayOutcome::Started) => {
                        let text = "▶ Tocando agora.";
                        match searching {
                            Some(mut m) => {
                                let _ = m.edit(&ctx.http, EditMessage::new().content(text)).await;
                            }
                            None => {
                                let _ = msg.channel_id.say(&ctx.http, text).await;
                            }
                        }
                    }
                    Ok(PlayOutcome::Queued { position }) => {
                        let text = format!("➕ Na fila (posição {position}).");
                        match searching {
                            Some(mut m) => {
                                let _ = m.edit(&ctx.http, EditMessage::new().content(&text)).await;
                            }
                            None => {
                                let _ = msg.channel_id.say(&ctx.http, &text).await;
                            }
                        }
                    }
                    Err(e) => {
                        let text = format!("❌ {e:#}");
                        match searching {
                            Some(mut m) => {
                                let _ = m.edit(&ctx.http, EditMessage::new().content(&text)).await;
                            }
                            None => {
                                let _ = msg.channel_id.say(&ctx.http, &text).await;
                            }
                        }
                    }
                }
                true
            }
            "skip" | "s" | "next" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                // Canal para continuar tocando: o do autor, ou o do bot
                // (skip sem estar no canal ainda avança a fila).
                let vc = match Self::author_voice(ctx, guild_id, msg.author.id) {
                    Some(c) => c,
                    None => match Self::bot_voice_channel(ctx, guild_id).await {
                        Some(c) => c,
                        None => {
                            let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                            return true;
                        }
                    },
                };
                match engine.skip(guild_id, vc, msg.channel_id).await {
                    Ok(true) => {
                        let _ = msg.channel_id.say(&ctx.http, "⏭ Pulada.").await;
                    }
                    _ => {
                        let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                    }
                }
                true
            }
            "stop" | "leave" | "sair" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                match engine.stop(guild_id).await {
                    Ok(_) => {
                        let _ = msg.channel_id.say(&ctx.http, "⏹ Parado, fila limpa.").await;
                    }
                    Err(e) => {
                        let _ = msg.channel_id.say(&ctx.http, format!("❌ {e:#}")).await;
                    }
                }
                true
            }
            "pause" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let ok = engine.pause(guild_id).await;
                let _ = msg
                    .channel_id
                    .say(
                        &ctx.http,
                        if ok {
                            "⏸ Pausado."
                        } else {
                            "❌ Nada tocando."
                        },
                    )
                    .await;
                true
            }
            "resume" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let ok = engine.resume(guild_id).await;
                let _ = msg
                    .channel_id
                    .say(
                        &ctx.http,
                        if ok {
                            "▶ Continuando."
                        } else {
                            "❌ Nada pausado."
                        },
                    )
                    .await;
                true
            }
            "queue" | "q" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let snap = engine.queue_snapshot(guild_id);
                let text = if snap.is_empty() {
                    "📭 Fila vazia.".to_string()
                } else {
                    let mut out = format!("📜 Fila ({}):\n", snap.len());
                    for (i, t) in snap.iter().take(10).enumerate() {
                        let title = if t.title.is_empty() {
                            &t.query
                        } else {
                            &t.title
                        };
                        out.push_str(&format!("{}. {title}\n", i + 1));
                    }
                    if snap.len() > 10 {
                        out.push_str(&format!("… e mais {}.\n", snap.len() - 10));
                    }
                    out
                };
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            "np" | "now" | "tocando" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let snap = engine.queue_snapshot(guild_id);
                let text = match snap.first() {
                    Some(t) => {
                        let title = if t.title.is_empty() {
                            &t.query
                        } else {
                            &t.title
                        };
                        format!("🎵 Tocando agora: {title}")
                    }
                    None => "📭 Nada tocando.".to_string(),
                };
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            _ => false,
        }
    }

    /// Sai do canal e limpa a fila quando todos os humanos saírem.
    async fn maybe_autoleave(ctx: &Context, old: &Option<VoiceState>, new: &VoiceState) {
        let Some(guild_id) = new.guild_id else { return };
        // Canal do bot (songbird registrado no TypeMap pelo register_songbird).
        let songbird = songbird::get(ctx).await;
        let bot_channel: Option<ChannelId> = songbird.as_ref().and_then(|sb| {
            sb.get(guild_id).and_then(|call| {
                call.try_lock()
                    .ok()
                    .and_then(|c| c.current_channel().map(|sc| ChannelId::new(sc.0.get())))
            })
        });
        let Some(bot_vc) = bot_channel else { return };
        // Alguém SAIU do canal do bot?
        let left_bot_channel = old.as_ref().and_then(|o| o.channel_id) == Some(bot_vc)
            && new.channel_id != Some(bot_vc);
        if !left_bot_channel {
            return;
        }
        // Ainda há humanos no canal?
        let humans_left = ctx
            .cache
            .guild(guild_id)
            .map(|g| {
                g.voice_states
                    .values()
                    .filter(|v| v.channel_id == Some(bot_vc))
                    .filter_map(|v| g.members.get(&v.user_id))
                    .any(|m| !m.user.bot)
            })
            .unwrap_or(true);
        if humans_left {
            return;
        }
        info!("[perf] canal vazio — saindo e limpando fila");
        let engine = Self::engine(ctx);
        let _ = engine.stop(guild_id).await;
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        info!(bot = self.bot.name(), user = %ready.user.name, "online");
        // O songbird registrado via `register_songbird()` é inicializado pelo
        // gateway neste ponto (`initialise_client_data` já rodou) — o engine
        // usa ESSA instância, nunca uma `Songbird::serenity()` órfã.
        if let Some(songbird) = songbird::get(&ctx).await {
            let engine =
                PlayerEngine::new(self.bot, songbird, ctx.http.clone(), self.state.clone());
            let mut data = ctx.data.write().await;
            data.insert::<EngineKey>(engine);
        } else {
            warn!(
                bot = self.bot.name(),
                "songbird ausente no ready — play indisponível"
            );
        }
    }

    async fn message(&self, ctx: Context, msg: Message) {
        if msg.author.bot {
            return;
        }
        self.handle_command(&ctx, &msg).await;
    }

    async fn voice_state_update(&self, ctx: Context, old: Option<VoiceState>, new: VoiceState) {
        Self::maybe_autoleave(&ctx, &old, &new).await;
    }
}

/// Sobe UM cliente Discord para a instância dada. Instala shutdown limpo
/// (`SIGINT`/`SIGTERM` → sai do canal + `ShuttingDown`) e roda até parar.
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
    let client = serenity::Client::builder(&cfg.token, intents)
        .event_handler(handler)
        .register_songbird()
        .type_map_insert::<BootInstant>(started_at)
        .type_map_insert::<InstanceConfig>(cfg.clone())
        .await?;
    info!(bot = cfg.bot.name(), prefix = %cfg.prefix, "conectando…");

    // Shutdown limpo: SIGINT/SIGTERM → para o cliente (o Drop do motor mata
    // os filhos via ChildGuard; o leave é feito pelo `stop` do autosair ou
    // pelo encerramento do processo).
    let mut client = client;
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let mut shutdown_tx = Some(shutdown_tx);
    let shard_manager = client.shard_manager.clone();
    tokio::spawn(async move {
        let sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
        let sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
        let (sig, mut sigint, mut sigterm) = match (sigint, sigterm) {
            (Ok(i), Ok(t)) => ("", i, t),
            _ => return,
        };
        tokio::select! {
            _ = sigint.recv() => { let _ = sig; info!("SIGINT — encerrando"); }
            _ = sigterm.recv() => { info!("SIGTERM — encerrando"); }
        }
        shard_manager.shutdown_all().await;
        if let Some(tx) = shutdown_tx.take() {
            let _ = tx.send(());
        }
    });
    tokio::select! {
        res = client.start() => {
            if let Err(e) = res {
                warn!("cliente caiu: {e:#}");
            }
        }
        _ = shutdown_rx => {
            info!("shutdown limpo concluído");
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_routing_myst1_bang_myst2_dot() {
        // myst1 escuta `!`, myst2 escuta `.`; ambos normalizam p/ mesmo nome.
        assert_eq!(Handler::strip_prefix('!', "!ping"), Some("ping"));
        assert_eq!(Handler::strip_prefix('.', ".ping"), Some("ping"));
        assert_eq!(Handler::strip_prefix('!', ".ping"), None);
        assert_eq!(Handler::strip_prefix('.', "!ping"), None);
        assert_eq!(Handler::strip_prefix('!', "!"), None);
        assert_eq!(Handler::strip_prefix('!', "  !queue  "), Some("queue"));
        assert_eq!(Handler::command_name("Ping arg"), "Ping");
        assert_eq!(
            Handler::command_name("playnext x").to_ascii_lowercase(),
            "playnext"
        );
    }

    #[test]
    fn expected_prefixes_match_bot() {
        assert_eq!(expected_prefix(BotId::Myst1), '!');
        assert_eq!(expected_prefix(BotId::Myst2), '.');
    }
}
