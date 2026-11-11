//! Estado de reprodução indexado por (bot, servidor).
//!
//! myst1 e myst2 podem ter filas diferentes no MESMO servidor. Cada bot fica
//! em no máximo um canal de voz por servidor.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::config::BotId;
use crate::format::MAX_QUEUE;

/// Uma faixa na fila. `queue[0]` é a faixa atual (Fase 1: só fila básica).
#[derive(Debug, Clone)]
pub struct Track {
    pub title: String,
    pub url: String,
}

/// Estado de um (bot, servidor).
#[derive(Debug, Default)]
pub struct GuildPlayback {
    pub queue: VecDeque<Track>,
}

/// Chave (bot, guild_id).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlaybackKey {
    pub bot: BotId,
    pub guild_id: u64,
}

/// Registro central, partilhado entre os dois clientes.
#[derive(Debug, Clone, Default)]
pub struct PlaybackState {
    inner: Arc<Mutex<HashMap<PlaybackKey, GuildPlayback>>>,
}

impl PlaybackState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn key(bot: BotId, guild_id: u64) -> PlaybackKey {
        PlaybackKey { bot, guild_id }
    }

    /// Enfileira no fim, respeitando o limite de 500. Retorna a posição (1-based).
    /// `None` = fila cheia.
    pub fn push(&self, bot: BotId, guild_id: u64, track: Track) -> Option<usize> {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        if entry.queue.len() >= MAX_QUEUE {
            return None;
        }
        entry.queue.push_back(track);
        Some(entry.queue.len())
    }

    /// Remove e devolve a faixa atual (`queue[0]`).
    pub fn pop_front(&self, bot: BotId, guild_id: u64) -> Option<Track> {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        map.get_mut(&Self::key(bot, guild_id))?.queue.pop_front()
    }

    /// Foto da fila (para `!queue`).
    #[must_use]
    pub fn snapshot(&self, bot: BotId, guild_id: u64) -> Vec<Track> {
        self.inner
            .lock()
            .expect("playback mutex envenenado")
            .get(&Self::key(bot, guild_id))
            .map(|g| g.queue.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Limpa a fila e devolve quantas faixas foram descartadas.
    pub fn clear(&self, bot: BotId, guild_id: u64) -> usize {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        map.remove(&Self::key(bot, guild_id))
            .map(|g| g.queue.len())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queues_are_independent_per_bot_and_guild() {
        let s = PlaybackState::new();
        let t = |n: &str| Track {
            title: n.into(),
            url: "u".into(),
        };
        s.push(BotId::Myst1, 1, t("a1")).unwrap();
        s.push(BotId::Myst2, 1, t("b1")).unwrap();
        s.push(BotId::Myst1, 2, t("c1")).unwrap();
        assert_eq!(s.snapshot(BotId::Myst1, 1).len(), 1);
        assert_eq!(s.snapshot(BotId::Myst2, 1)[0].title, "b1");
        assert_eq!(s.snapshot(BotId::Myst1, 2)[0].title, "c1");
        assert!(s.snapshot(BotId::Myst2, 2).is_empty());
    }

    #[test]
    fn queue_cap_is_500() {
        let s = PlaybackState::new();
        let t = Track {
            title: "x".into(),
            url: "u".into(),
        };
        for _ in 0..MAX_QUEUE {
            assert!(s.push(BotId::Myst1, 9, t.clone()).is_some());
        }
        assert!(s.push(BotId::Myst1, 9, t).is_none());
        assert_eq!(s.clear(BotId::Myst1, 9), MAX_QUEUE);
    }
}
