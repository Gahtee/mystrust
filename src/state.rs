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
    pub loop_enabled: bool,
    pub autoplay_enabled: bool,
    pub recent_queries: VecDeque<String>,
    pub bass_db: f32,
    pub nightcore_rate: f32,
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

    /// Enfileira no fim, respeitando o limite de 500. Retorna
    /// `Some((posição 1-based, was_empty))` — `was_empty` é lido sob o MESMO
    /// lock, atomicamente (item 4: só um `play` concorrente vê `true`).
    /// `None` = fila cheia.
    pub fn push(&self, bot: BotId, guild_id: u64, track: Track) -> Option<(usize, bool)> {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        if entry.queue.len() >= MAX_QUEUE {
            return None;
        }
        let was_empty = entry.queue.is_empty();
        entry.queue.push_back(track);
        Some((entry.queue.len(), was_empty))
    }

    /// Remove e devolve a faixa atual (`queue[0]`).
    pub fn pop_front(&self, bot: BotId, guild_id: u64) -> Option<Track> {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        map.get_mut(&Self::key(bot, guild_id))?.queue.pop_front()
    }

    /// Insere na posição 1-based entre as próximas faixas (0 = após atual).
    pub fn insert_after_current(&self, bot: BotId, guild_id: u64, track: Track) -> Option<usize> {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        if entry.queue.len() >= MAX_QUEUE {
            return None;
        }
        let idx = 1.min(entry.queue.len());
        entry.queue.insert(idx, track);
        Some(idx)
    }

    /// Remove faixa por posição 1-based entre próximas (1 = queue[1]).
    pub fn remove_at(&self, bot: BotId, guild_id: u64, pos: usize) -> Option<Track> {
        if pos == 0 {
            return None;
        }
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.get_mut(&Self::key(bot, guild_id))?;
        if pos >= entry.queue.len() {
            return None;
        }
        entry.queue.remove(pos)
    }

    /// Move faixa entre posições 1-based das próximas (1 = queue[1]).
    pub fn move_next(&self, bot: BotId, guild_id: u64, from: usize, to: usize) -> Option<String> {
        if from == 0 || to == 0 || from == to {
            return None;
        }
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.get_mut(&Self::key(bot, guild_id))?;
        let max = entry.queue.len().saturating_sub(1);
        if from > max || to > max {
            return None;
        }
        let track = entry.queue.remove(from)?;
        let title = if track.title.is_empty() {
            track.query.clone()
        } else {
            track.title.clone()
        };
        entry.queue.insert(to, track);
        Some(title)
    }

    /// Embaralha as próximas faixas, mantendo `queue[0]`.
    pub fn shuffle_next(&self, bot: BotId, guild_id: u64) -> bool {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        use std::time::{SystemTime, UNIX_EPOCH};
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let Some(entry) = map.get_mut(&Self::key(bot, guild_id)) else {
            return false;
        };
        if entry.queue.len() <= 2 {
            return false;
        }
        let mut tail: Vec<_> = entry.queue.drain(1..).collect();
        let mut seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for i in (1..tail.len()).rev() {
            let mut h = DefaultHasher::new();
            seed.hash(&mut h);
            i.hash(&mut h);
            seed = h.finish() as u128;
            let j = (seed as usize) % (i + 1);
            tail.swap(i, j);
        }
        for t in tail {
            entry.queue.push_back(t);
        }
        true
    }

    /// Liga/desliga loop da faixa atual.
    pub fn toggle_loop(&self, bot: BotId, guild_id: u64) -> bool {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        entry.loop_enabled = !entry.loop_enabled;
        entry.loop_enabled
    }

    #[must_use]
    pub fn loop_enabled(&self, bot: BotId, guild_id: u64) -> bool {
        self.inner
            .lock()
            .expect("playback mutex envenenado")
            .get(&Self::key(bot, guild_id))
            .is_some_and(|g| g.loop_enabled)
    }

    pub fn toggle_autoplay(&self, bot: BotId, guild_id: u64) -> bool {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        entry.autoplay_enabled = !entry.autoplay_enabled;
        entry.autoplay_enabled
    }

    #[must_use]
    pub fn autoplay_enabled(&self, bot: BotId, guild_id: u64) -> bool {
        self.inner
            .lock()
            .expect("playback mutex envenenado")
            .get(&Self::key(bot, guild_id))
            .is_some_and(|g| g.autoplay_enabled)
    }

    pub fn set_autoplay(&self, bot: BotId, guild_id: u64, on: bool) -> bool {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        entry.autoplay_enabled = on;
        on
    }

    pub fn bass_db(&self, bot: BotId, guild_id: u64) -> f32 {
        self.inner
            .lock()
            .expect("playback mutex envenenado")
            .get(&Self::key(bot, guild_id))
            .map(|g| g.bass_db)
            .unwrap_or(0.0)
    }

    pub fn nightcore_rate(&self, bot: BotId, guild_id: u64) -> f32 {
        let r = self
            .inner
            .lock()
            .expect("playback mutex envenenado")
            .get(&Self::key(bot, guild_id))
            .map(|g| g.nightcore_rate)
            .unwrap_or(1.0);
        if r <= 0.0 {
            1.0
        } else {
            r
        }
    }

    pub fn set_bass_db(&self, bot: BotId, guild_id: u64, db: f32) -> f32 {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        entry.bass_db = db.max(0.0);
        entry.bass_db
    }

    pub fn set_nightcore_rate(&self, bot: BotId, guild_id: u64, rate: f32) -> f32 {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        entry.nightcore_rate = if rate <= 0.0 { 1.0 } else { rate };
        entry.nightcore_rate
    }

    pub fn push_recent(&self, bot: BotId, guild_id: u64, query: String) {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let entry = map.entry(Self::key(bot, guild_id)).or_default();
        if query.is_empty() || entry.recent_queries.iter().any(|q| q == &query) {
            return;
        }
        entry.recent_queries.push_back(query);
        while entry.recent_queries.len() > 30 {
            entry.recent_queries.pop_front();
        }
    }

    #[must_use]
    pub fn recent_queries(&self, bot: BotId, guild_id: u64) -> Vec<String> {
        self.inner
            .lock()
            .expect("playback mutex envenenado")
            .get(&Self::key(bot, guild_id))
            .map(|g| g.recent_queries.iter().cloned().collect())
            .unwrap_or_default()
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

    /// Remove tudo após a faixa atual. Retorna quantas faixas foram removidas.
    pub fn clear_upcoming(&self, bot: BotId, guild_id: u64) -> usize {
        let mut map = self.inner.lock().expect("playback mutex envenenado");
        let Some(entry) = map.get_mut(&Self::key(bot, guild_id)) else {
            return 0;
        };
        if entry.queue.is_empty() {
            return 0;
        }
        let removed = entry.queue.len().saturating_sub(1);
        let current = entry.queue.pop_front();
        entry.queue.clear();
        if let Some(c) = current {
            entry.queue.push_back(c);
        }
        removed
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

    #[test]
    fn queue_ops_remove_move_shuffle_loop() {
        let s = PlaybackState::new();
        for n in ["a", "b", "c", "d"] {
            s.push(BotId::Myst1, 1, Track::pending(n, "u")).unwrap();
        }
        assert_eq!(s.remove_at(BotId::Myst1, 1, 2).unwrap().query, "c");
        assert_eq!(s.move_next(BotId::Myst1, 1, 2, 1).unwrap(), "⏳ d");
        assert!(s.shuffle_next(BotId::Myst1, 1));
        assert!(!s.loop_enabled(BotId::Myst1, 1));
        assert!(s.toggle_loop(BotId::Myst1, 1));
        assert!(s.loop_enabled(BotId::Myst1, 1));
    }
}
