//! Estado de reprodução indexado por (bot, servidor).
//!
//! myst1 e myst2 podem ter filas diferentes no MESMO servidor. Cada bot fica
//! em no máximo um canal de voz por servidor.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::config::BotId;
use crate::format::MAX_QUEUE;

/// Uma faixa na fila. Campos da especificação Fase 1 (play otimista preenche
/// o resto depois sem trocar o item).
#[derive(Debug, Clone)]
pub struct Track {
    pub title: String,
    pub url: String,
    pub thumbnail: Option<String>,
    pub uploader: String,
    pub duration: Option<f64>,
    pub is_opus: Option<bool>,
    pub requested_by: String,
    pub query: String,
}

impl Track {
    /// Item mínimo: só o que o `play` sabe (query ou URL). O resolve preenche.
    #[must_use]
    pub fn pending(query: &str, requested_by: &str) -> Self {
        Self {
            title: format!("⏳ {query}"),
            url: String::new(),
            thumbnail: None,
            uploader: "Desconhecido".into(),
            duration: None,
            is_opus: None,
            requested_by: requested_by.into(),
            query: query.into(),
        }
    }
}

/// Estado de um (bot, servidor).
#[derive(Debug, Default)]
pub struct GuildPlayback {
    pub queue: VecDeque<Track>,
    /// Incrementado a cada faixa nova; eventos de faixas antigas são ignorados.
    pub generation: u64,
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

    /// Geração atual (para ignorar eventos de faixas antigas).
    #[must_use]
    pub fn generation(&self, bot: BotId, guild_id: u64) -> u64 {
        self.inner
            .lock()
            .expect("playback mutex envenenado")
            .get(&Self::key(bot, guild_id))
            .map(|g| g.generation)
            .unwrap_or(0)
    }

    /// Troca a faixa atual (`queue[0]`) pelos metadados resolvidos, bumpando
    /// a geração. `None` se a fila estiver vazia.
    pub fn resolve_current(&self, bot: BotId, guild_id: u64, meta: Track) -> Option<u64> {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.get_mut(&Self::key(bot, guild_id))?;
        let cur = entry.queue.front_mut()?;
        *cur = meta;
        entry.generation = entry.generation.wrapping_add(1);
        Some(entry.generation)
    }

    /// Bumpe a geração sem trocar a faixa (skip/stop invalidam o End velho).
    pub fn bump_generation(&self, bot: BotId, guild_id: u64) -> u64 {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        entry.generation = entry.generation.wrapping_add(1);
        entry.generation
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
        let t = |n: &str| Track::pending(n, "user");
        s.push(BotId::Myst1, 1, t("a1")).unwrap();
        s.push(BotId::Myst2, 1, t("b1")).unwrap();
        s.push(BotId::Myst1, 2, t("c1")).unwrap();
        assert_eq!(s.snapshot(BotId::Myst1, 1).len(), 1);
        assert_eq!(s.snapshot(BotId::Myst2, 1)[0].query, "b1");
        assert_eq!(s.snapshot(BotId::Myst1, 2)[0].query, "c1");
        assert!(s.snapshot(BotId::Myst2, 2).is_empty());
    }

    #[test]
    fn queue_cap_is_500() {
        let s = PlaybackState::new();
        let t = Track::pending("x", "u");
        for _ in 0..MAX_QUEUE {
            assert!(s.push(BotId::Myst1, 9, t.clone()).is_some());
        }
        assert!(s.push(BotId::Myst1, 9, t).is_none());
        assert_eq!(s.clear(BotId::Myst1, 9), MAX_QUEUE);
    }

    #[test]
    fn generation_bumps_on_resolve_ignores_stale() {
        let s = PlaybackState::new();
        s.push(BotId::Myst1, 1, Track::pending("q", "u")).unwrap();
        assert_eq!(s.generation(BotId::Myst1, 1), 0);
        let g = s
            .resolve_current(BotId::Myst1, 1, Track::pending("r", "u"))
            .unwrap();
        assert_eq!(g, 1);
        assert_eq!(s.generation(BotId::Myst1, 1), 1);
        // Evento velho (geração 0) não bate com a atual (1) → ignorar.
        assert_ne!(0, s.generation(BotId::Myst1, 1));
        // Fila vazia: resolve devolve None.
        assert!(s
            .resolve_current(BotId::Myst1, 2, Track::pending("z", "u"))
            .is_none());
    }

    #[test]
    fn skip_stop_bump_generation_to_invalidate_stale_end() {
        // Simula: faixa 1 tocando (gen 1) → skip bumpeia → End velho ignorado.
        let s = PlaybackState::new();
        s.push(BotId::Myst1, 1, Track::pending("faixa1", "u"))
            .unwrap();
        s.push(BotId::Myst1, 1, Track::pending("faixa2", "u"))
            .unwrap();
        let g1 = s
            .resolve_current(BotId::Myst1, 1, Track::pending("faixa1-ok", "u"))
            .unwrap();
        // skip: bump + pop.
        let bumped = s.bump_generation(BotId::Myst1, 1);
        assert_eq!(bumped, g1 + 1);
        s.pop_front(BotId::Myst1, 1);
        assert_eq!(s.generation(BotId::Myst1, 1), g1 + 1);
        // End da faixa velha carrega g1 → diferente da atual → ignorar.
        assert_ne!(g1, s.generation(BotId::Myst1, 1));
        // Resta a faixa 2.
        assert_eq!(s.snapshot(BotId::Myst1, 1).len(), 1);
        assert_eq!(s.snapshot(BotId::Myst1, 1)[0].query, "faixa2");
    }
}
