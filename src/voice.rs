//! Entrada/voz por (bot, servidor) — Fase 0: só join/leave com timeout.
//!
//! Limites da especificação: entrar no canal em paralelo à resolução, timeout
//! de 20 s, falha ⇒ mensagem de erro + limpeza. Sem órfãos no stop.

use std::time::Duration;

use anyhow::Result;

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

/// Mescla contexto em erros de voz sem perder a causa.
pub fn voice_ctx<T>(what: &str) -> impl FnOnce(anyhow::Error) -> anyhow::Error + '_ {
    move |e: anyhow::Error| e.context(format!("voz: {what}"))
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
