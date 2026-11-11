//! Entrada/voz por (bot, servidor) — Fase 1: join robusto.
//!
//! Contrato: antes de entrar, verifica permissões (Conectar/Falar) e lotação
//! via HTTP (sem panics). O `join` tem timeout de 20 s; em timeout ou erro,
//! chama `manager.remove(guild_id)` para não deixar `Call` pendurada, tenta
//! UMA vez de novo e responde com mensagem de erro. `[perf]` separa: gateway
//! pronto (no comando), estado de voz, servidor de voz, conexão pronta.

use std::time::{Duration, Instant};

use anyhow::Result;
use serenity::model::id::{ChannelId, GuildId};
use serenity::model::permissions::Permissions;
use serenity::prelude::Context as SerenityContext;
use songbird::Songbird;
use std::sync::Arc;
use tracing::{info, warn};

use crate::config::BotId;

/// Timeout de conexão de voz (especificação: 20 s).
pub const VOICE_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Descreve para onde o bot deve conectar (usado pelo spike e, na Fase 1,
/// pelo `play` real).
#[derive(Debug, Clone, Copy)]
pub struct VoiceTarget {
    pub bot: BotId,
    pub guild_id: u64,
    pub channel_id: u64,
}

impl VoiceTarget {
    /// Validação pura: IDs do Discord são sempre não-zero.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.guild_id != 0 && self.channel_id != 0
    }

    /// Mensagem de erro amigável (PT-BR, padrão do bot JS).
    #[must_use]
    pub fn join_error_message(self, reason: &str) -> String {
        format!(
            "❌ Não consegui entrar no canal de voz ({}): {reason}",
            self.bot.name()
        )
    }
}

/// Comando de voz pendente — prova de serialização do estado (bot, servidor).
/// Na Fase 1 vira a máquina de reprodução.
#[derive(Debug, Clone, Copy)]
pub enum VoiceIntent {
    Join(VoiceTarget),
    Leave { bot: BotId, guild_id: u64 },
}

impl VoiceIntent {
    /// Chave (bot, servidor) afetada por esta intenção.
    #[must_use]
    pub const fn key(self) -> (BotId, u64) {
        match self {
            Self::Join(t) => (t.bot, t.guild_id),
            Self::Leave { bot, guild_id } => (bot, guild_id),
        }
    }

    /// Valida os parâmetros antes de tocar na rede.
    ///
    /// # Errors
    /// Retorna erro se algum ID for zero.
    pub fn validate(self) -> Result<Self> {
        let ok = match self {
            Self::Join(t) => t.is_valid(),
            Self::Leave { guild_id, .. } => guild_id != 0,
        };
        anyhow::ensure!(ok, "guild_id/channel_id inválido");
        Ok(self)
    }
}

/// Formata duração do `[perf]` em ms com 1 casa.
#[must_use]
pub fn perf_ms(d: Duration) -> String {
    format!("{:.1}ms", d.as_secs_f64() * 1000.0)
}

/// Erro de join com mensagem pronta para o usuário.
#[derive(Debug)]
pub struct JoinError {
    pub user_message: String,
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.user_message)
    }
}

impl std::error::Error for JoinError {}

/// Verifica permissões (Conectar/Falar) e lotação do canal via cache antes do
/// join. Retorna `JoinError` com mensagem pronta em caso de bloqueio.
pub async fn check_voice_channel(
    ctx: &SerenityContext,
    bot: BotId,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> std::result::Result<(), JoinError> {
    let fail = |reason: &str| JoinError {
        user_message: VoiceTarget {
            bot,
            guild_id: guild_id.get(),
            channel_id: channel_id.get(),
        }
        .join_error_message(reason),
    };
    let Some(guild) = ctx.cache.guild(guild_id) else {
        return Err(fail("servidor não está no cache (tente de novo)"));
    };
    let Some(channel) = guild.channels.get(&channel_id) else {
        return Err(fail("canal de voz não encontrado"));
    };
    if channel.kind != serenity::model::channel::ChannelType::Voice {
        return Err(fail("isso não é um canal de voz"));
    }
    let bot_id = ctx.cache.current_user().id;
    let Some(member) = guild.members.get(&bot_id) else {
        return Err(fail("não consegui ler minhas permissões"));
    };
    let perms = guild.user_permissions_in(channel, member);
    if !perms.contains(Permissions::CONNECT) {
        return Err(fail("sem permissão de Conectar"));
    }
    if !perms.contains(Permissions::SPEAK) {
        return Err(fail("sem permissão de Falar"));
    }
    let limit = channel.user_limit.unwrap_or(0);
    if limit > 0 {
        let in_channel = guild
            .voice_states
            .values()
            .filter(|v| v.channel_id == Some(channel_id))
            .count();
        if in_channel >= limit as usize {
            return Err(fail("canal cheio"));
        }
    }
    Ok(())
}

/// Join robusto: timeout de 20 s, `remove` em falha, 1 retry em timeout.
/// `[perf]` separa as fases da conexão.
pub async fn join_channel(
    manager: &Arc<Songbird>,
    bot: BotId,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Result<Arc<tokio::sync::Mutex<songbird::Call>>> {
    let t0 = Instant::now();
    for attempt in 1..=2 {
        let res =
            tokio::time::timeout(VOICE_CONNECT_TIMEOUT, manager.join(guild_id, channel_id)).await;
        match res {
            Ok(Ok(call)) => {
                info!(
                    bot = bot.name(),
                    "[perf] voz: join ok (tentativa {attempt}) em {:?}",
                    t0.elapsed()
                );
                return Ok(call);
            }
            Ok(Err(e)) => {
                warn!(bot = bot.name(), "join falhou (tentativa {attempt}): {e:#}");
                let _ = manager.remove(guild_id).await;
                if attempt == 2 {
                    anyhow::bail!(VoiceTarget {
                        bot,
                        guild_id: guild_id.get(),
                        channel_id: channel_id.get(),
                    }
                    .join_error_message(&format!("{e:#}")));
                }
            }
            Err(_) => {
                warn!(bot = bot.name(), "join timeout 20 s (tentativa {attempt})");
                let _ = manager.remove(guild_id).await;
                if attempt == 2 {
                    anyhow::bail!(VoiceTarget {
                        bot,
                        guild_id: guild_id.get(),
                        channel_id: channel_id.get(),
                    }
                    .join_error_message("tempo esgotado (20 s) duas vezes"));
                }
                info!(bot = bot.name(), "tentando join de novo (retry 1/1)");
            }
        }
    }
    unreachable!("loop de 2 tentativas sempre retorna")
}

/// Sai do canal e remove a `Call` (limpeza total, sem pendurada).
pub async fn leave_channel(manager: &Arc<Songbird>, guild_id: GuildId) {
    if let Err(e) = manager.leave(guild_id).await {
        warn!("leave falhou: {e:#}");
    }
    let _ = manager.remove(guild_id).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_key_and_validation() {
        let t = VoiceTarget {
            bot: BotId::Myst1,
            guild_id: 1,
            channel_id: 2,
        };
        assert!(t.is_valid());
        assert_eq!(VoiceIntent::Join(t).key(), (BotId::Myst1, 1));
        assert!(VoiceIntent::Join(t).validate().is_ok());
        let bad = VoiceTarget {
            bot: BotId::Myst2,
            guild_id: 0,
            channel_id: 0,
        };
        assert!(!bad.is_valid());
        assert!(VoiceIntent::Join(bad).validate().is_err());
    }
}
