//! Fonte de PCM para o spike de voz da Fase 0.
//!
//! Gera um tom senoidal estéreo 48 kHz como bytes `f32` intercalados, aplica
//! ganho lido de um `AtomicU32` (prova de mudança de parâmetro em tempo real)
//! e mistura um overlay de SFX (outro tom, com duck da música) — tudo antes do
//! Opus, sem processos novos.

use std::io::{Read, Result as IoResult, Seek, SeekFrom};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use symphonia::core::io::MediaSource;

/// Controles ao vivo do leitor (partilhados por `Arc` com quem toca).
#[derive(Debug, Default)]
pub struct LiveControls {
    /// Ganho da música em milésimos (1000 = 1.0). Troca instantânea via atômico.
    pub music_gain_milli: AtomicU32,
    /// 0 = overlay desligado; >0 = nº de amostras restantes do SFX.
    pub sfx_remaining: AtomicU32,
}

impl LiveControls {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            music_gain_milli: AtomicU32::new(1000),
            sfx_remaining: AtomicU32::new(0),
        })
    }
}

/// Leitor PCM: seno 440 Hz (música) + seno 880 Hz (SFX overlay).
///
/// Implementa [`MediaSource`] para alimentar o `RawAdapter` do songbird
/// (que espera bytes `f32` intercalados + header de 16 bytes que ele mesmo
/// adiciona). Amostras em `f32` nativo, estéreo, 48 kHz.
pub struct SpikePcmReader {
    controls: Arc<LiveControls>,
    /// Fase da senoide da música (rad).
    phase_music: f64,
    /// Fase da senoide do SFX (rad).
    phase_sfx: f64,
    music_freq: f64,
    sfx_freq: f64,
}

impl SpikePcmReader {
    #[must_use]
    pub fn new(controls: Arc<LiveControls>) -> Self {
        Self {
            controls,
            phase_music: 0.0,
            phase_sfx: 0.0,
            music_freq: 440.0,
            sfx_freq: 880.0,
        }
    }

    fn next_frame(&mut self) -> (f32, f32) {
        const SR: f64 = 48_000.0;
        let gain = f64::from(self.controls.music_gain_milli.load(Ordering::Relaxed)) / 1000.0;
        let step_m = 2.0 * std::f64::consts::PI * self.music_freq / SR;
        let step_s = 2.0 * std::f64::consts::PI * self.sfx_freq / SR;
        self.phase_music = (self.phase_music + step_m) % (2.0 * std::f64::consts::PI);
        self.phase_sfx = (self.phase_sfx + step_s) % (2.0 * std::f64::consts::PI);

        // Música com duck de 0,35x quando o overlay está ativo (regra da Fase 3).
        // `fetch_update` exigiria rustc 1.95+; loop CAS abaixo é MSRV 1.83.
        let mut sfx_on = false;
        let mut cur = self.controls.sfx_remaining.load(Ordering::Relaxed);
        while cur >= 2 {
            match self.controls.sfx_remaining.compare_exchange_weak(
                cur,
                cur - 2,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    sfx_on = true;
                    break;
                }
                Err(next) => cur = next,
            }
        }
        let duck = if sfx_on { 0.35 } else { 1.0 };
        let music = (self.phase_music.sin() * 0.3 * gain * duck) as f32;
        let sfx = if sfx_on {
            (self.phase_sfx.sin() * 0.3 * 2.5) as f32
        } else {
            0.0
        };
        let mixed = (music + sfx).clamp(-1.0, 1.0);
        (mixed, mixed)
    }
}

impl Read for SpikePcmReader {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        // Completa frames estéreo f32 (8 bytes cada); resto fica para a próxima.
        let frames = buf.len() / 8;
        if frames == 0 {
            return Ok(0);
        }
        for i in 0..frames {
            let (l, r) = self.next_frame();
            buf[i * 8..i * 8 + 4].copy_from_slice(&l.to_le_bytes());
            buf[i * 8 + 4..i * 8 + 8].copy_from_slice(&r.to_le_bytes());
        }
        Ok(frames * 8)
    }
}

impl Seek for SpikePcmReader {
    fn seek(&mut self, _pos: SeekFrom) -> IoResult<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "spike PCM não é seekable",
        ))
    }

    fn stream_position(&mut self) -> IoResult<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "spike PCM não é seekable",
        ))
    }
}

impl MediaSource for SpikePcmReader {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}
