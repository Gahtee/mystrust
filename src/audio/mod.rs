//! Áudio: fontes de PCM + leitores.
//!
//! - [`source`]: Fase 1 — `AudioSource` (stdout do ffmpeg → `RawAdapter`).
//! - Spike da Fase 0 (seno sintético) removido; o exemplo `spike_voice` foi
//!   arquivado como prova de conceito.

pub mod source;

pub use source::{ffmpeg_args, AudioSource, ChildGuard, LiveGains};
