//! Motor de reprodução por (bot, servidor) — Fase 1.
//!
//! Arquitetura: o `discord.rs` recebe comandos e chama este motor (`Arc`);
//! o motor mantém a fila pura (`PlaybackState`) + o ao-vivo (`live`:
//! processos + `TrackHandle` + geração). O evento `End` da faixa dispara um
//! handler que avança a fila SE a geração ainda for a mesma.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use serenity::http::Http;
use serenity::model::id::{ChannelId, GuildId};
use songbird::events::{Event, EventContext, TrackEvent};
use songbird::input::RawAdapter;
use songbird::tracks::{Track, TrackHandle};
use songbird::{EventHandler as SongbirdEventHandler, Songbird};
use tokio::sync::{Mutex, Semaphore};
use tracing::{info, warn};

/// Semáforo de resolução: UM yt-dlp por vez por processo (o Pi satura com o
/// challenge a 175% CPU; 2+ simultâneos degradam todos). `acquire` com o
/// timeout do yt-dlp; a Fase 2 dará prioridade ao pedido do usuário.
fn resolve_semaphore() -> &'static Semaphore {
    use std::sync::OnceLock;
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(1))
}

use crate::audio::{AudioSource, ChildGuard, LiveGains};
use crate::config::BotId;
use crate::resolve::{resolve_track, YTDLP_TIMEOUT};
use crate::state::{PlaybackState, Track as QueueTrack};

/// Estado vivo de reprodução (fora da fila pura): processos + handle.
struct LivePlayback {
    guard: ChildGuard,
    handle: TrackHandle,
    #[allow(dead_code)]
    gains: Arc<LiveGains>,
    generation: u64,
    /// Quando a faixa começou (para detectar End precoce = erro).
    started_at: Instant,
    /// Título resolvido (para a mensagem de erro).
    track_title: String,
    /// Duração esperada em segundos (None = desconhecida/live).
    expected_duration: Option<f64>,
}

/// Faixa que terminou em menos que isso sem ter produzido áudio = erro,
/// não "fim natural". O ffmpeg que falha ao abrir a URL (watch URL,
/// 403, rede) fecha o stdout em ms; o symphonia vê EOF e o songbird
/// dispara End — sem este guarda, o bot sairia do canal em silêncio.
pub const MIN_PLAY_SECONDS: f64 = 2.0;

/// Decide se um End é erro: terminou antes de `MIN_PLAY_SECONDS` mas a faixa
/// deveria durar mais (ou tem duração desconhecida e mal começou).
/// Função pura para teste unitário.
#[must_use]
pub fn is_premature_end(elapsed_secs: f64, expected_duration: Option<f64>) -> bool {
    if elapsed_secs >= MIN_PLAY_SECONDS {
        return false;
    }
    match expected_duration {
        // Faixa curta de verdade (< 2 s): fim natural.
        Some(d) if d <= MIN_PLAY_SECONDS => false,
        // Deveria durar mais (ou duração desconhecida) mas acabou em < 2 s.
        _ => true,
    }
}

/// Motor: um por processo (partilhado entre guilds do MESMO bot).
pub struct PlayerEngine {
    bot: BotId,
    songbird: Arc<Songbird>,
    http: Arc<Http>,
    state: PlaybackState,
}

impl PlayerEngine {
    #[must_use]
    pub fn new(
        bot: BotId,
        songbird: Arc<Songbird>,
        http: Arc<Http>,
        state: PlaybackState,
    ) -> Arc<Self> {
        Arc::new(Self {
            bot,
            songbird,
            http,
            state,
        })
    }

    fn live_guard() -> Arc<Mutex<HashMap<u64, LivePlayback>>> {
        use std::sync::OnceLock;
        static LIVE: OnceLock<Arc<Mutex<HashMap<u64, LivePlayback>>>> = OnceLock::new();
        LIVE.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
            .clone()
    }

    /// `play`: enfileira; se a fila estava vazia, começa IMEDIATAMENTE com o
    /// que já se sabe (URL ou `ytsearch1:`), sem esperar o metadado (~8 s).
    /// O metadado continua em paralelo e atualiza título quando chega.
    pub async fn play(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        query: String,
        requested_by: String,
    ) -> Result<PlayOutcome> {
        let t_cmd = Instant::now();
        let was_empty = self.state.snapshot(self.bot, guild_id.get()).is_empty();
        let track = QueueTrack::pending(&query, &requested_by);
        let pos = self
            .state
            .push(self.bot, guild_id.get(), track)
            .context("fila cheia (500)")?;
        info!(
            bot = self.bot.name(),
            "[perf] comando recebido: play query={query:?} pos={pos}"
        );

        if !was_empty {
            return Ok(PlayOutcome::Queued { position: pos });
        }
        self.start_current(guild_id, channel_id, text_channel, t_cmd)
            .await?;
        Ok(PlayOutcome::Started)
    }

    /// Inicia a faixa atual (`queue[0]`): join + resolve em paralelo, depois
    /// ffmpeg na URL direta. End precoce (< 2 s) vira erro com mensagem.
    async fn start_current(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        t_cmd: Instant,
    ) -> Result<()> {
        let cur = self
            .state
            .snapshot(self.bot, guild_id.get())
            .into_iter()
            .next()
            .context("fila vazia ao iniciar")?;
        let gen = self.state.generation(self.bot, guild_id.get());

        // 1) Join + resolve em paralelo: UMA chamada de yt-dlp devolve
        // metadado + URL de stream + http_headers. O ffmpeg SÓ abre URL
        // direta de mídia (googlevideo) — nunca watch URL nem `ytsearch1:`.
        let t_join = Instant::now();
        // Semáforo: 1 yt-dlp por vez (com timeout de espera = timeout do resolve).
        let _permit = tokio::time::timeout(YTDLP_TIMEOUT, resolve_semaphore().acquire())
            .await
            .context("fila de resolução cheia (timeout de espera)")?
            .map_err(|e| anyhow::anyhow!("semáforo de resolução: {e}"))?;
        let (join_res, resolve_res) = tokio::join!(
            crate::voice::join_channel(&self.songbird, self.bot, guild_id, channel_id),
            resolve_track(&cur.query, &cur.requested_by),
        );
        let handler_lock = join_res?;
        info!(
            "[perf] join concluído em {:?} (desde comando: {:?})",
            t_join.elapsed(),
            t_cmd.elapsed()
        );
        let resolved = resolve_res?;
        info!(
            bot = self.bot.name(),
            "[perf] yt-dlp terminado: '{}' ({}s)",
            resolved.track.title,
            resolved.track.duration.unwrap_or(-1.0)
        );
        // Atualiza a fila com os metadados reais (bump de geração).
        let gen = self
            .state
            .resolve_current(self.bot, guild_id.get(), resolved.track.clone())
            .unwrap_or(gen);
        let (stream_url, headers) = match &resolved.stream {
            Some(s) => (s.url.clone(), s.headers.clone()),
            None => (resolved.track.url.clone(), None),
        };

        // 2) ffmpeg (URL direta + headers) → AudioSource → RawAdapter → play.
        let t_stream = Instant::now();
        let (stdout, guard) =
            match crate::audio::source::spawn_ffmpeg(&stream_url, headers.as_deref()) {
                Ok((out, ff)) => {
                    let mut g = ChildGuard::new(&cur.query);
                    g.set_ffmpeg(ff);
                    (out, g)
                }
                Err(e) => {
                    // Fallback UMA vez: yt-dlp -o - | ffmpeg (só se parecer 403).
                    let msg = format!("{e:#}");
                    if msg.contains("403") || msg.contains("Forbidden") {
                        warn!("ffmpeg 403 — fallback yt-dlp -o - (1x)");
                        let (yt, out, ff) =
                            crate::audio::source::spawn_fallback(&resolved.track.url)?;
                        let mut g = ChildGuard::new(&cur.query);
                        g.set_ffmpeg(ff);
                        g.set_fallback_ytdlp(yt);
                        (out, g)
                    } else {
                        return Err(e);
                    }
                }
            };
        let gains = LiveGains::new();
        let source = AudioSource::new(stdout, gains.clone());
        let adapter = RawAdapter::new(source, 48_000, 2);
        let input = songbird::input::Input::from(adapter);
        let songbird_track = Track::from(input);
        info!(
            "[perf] primeiro PCM enfileirado em {:?}",
            t_stream.elapsed()
        );

        let handle = {
            let mut handler = handler_lock.lock().await;
            handler.stop();
            handler.play(songbird_track)
        };
        // Evento End → avança a fila SE a geração ainda for a atual.
        let engine = Arc::clone(self);
        struct EndHandler {
            engine: Arc<PlayerEngine>,
            guild_id: GuildId,
            channel_id: ChannelId,
            text_channel: ChannelId,
            generation: u64,
        }
        #[serenity::async_trait]
        impl SongbirdEventHandler for EndHandler {
            async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
                let engine = self.engine.clone();
                let gid = self.guild_id;
                let cid = self.channel_id;
                let tcid = self.text_channel;
                let gen = self.generation;
                tokio::spawn(async move {
                    engine.on_track_end(gid, cid, tcid, gen).await;
                });
                None
            }
        }
        let _ = handle.add_event(
            Event::Track(TrackEvent::End),
            EndHandler {
                engine,
                guild_id,
                channel_id,
                text_channel,
                generation: gen,
            },
        );

        {
            let live = Self::live_guard();
            let mut live = live.lock().await;
            if let Some(old) = live.remove(&guild_id.get()) {
                drop(old);
            }
            live.insert(
                guild_id.get(),
                LivePlayback {
                    started_at: Instant::now(),
                    track_title: resolved.track.title.clone(),
                    expected_duration: resolved.track.duration,
                    guard,
                    handle,
                    gains,
                    generation: gen,
                },
            );
        }
        info!(
            "[perf] faixa tocando em {:?} (desde comando)",
            t_cmd.elapsed()
        );
        Ok(())
    }

    /// Fim de faixa: se a geração ainda for a atual, remove `queue[0]` e toca
    /// a próxima; se a fila esvaziou, sai do canal. Eventos velhos = no-op.
    /// End precoce (< 2 s sem áudio) = ERRO: avisa no texto e só então limpa.
    async fn on_track_end(
        self: Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        gen: u64,
    ) {
        let cur_gen = self.state.generation(self.bot, guild_id.get());
        if cur_gen != gen {
            info!("[perf] End ignorado (gen velha {gen} != atual {cur_gen})");
            return;
        }
        // Captura dados do live ANTES do stop (para a mensagem de erro).
        let (elapsed, title, expected) = {
            let live = Self::live_guard();
            let live = live.lock().await;
            match live.get(&guild_id.get()) {
                Some(l) => (
                    l.started_at.elapsed(),
                    l.track_title.clone(),
                    l.expected_duration,
                ),
                None => (std::time::Duration::from_secs(999), String::new(), None),
            }
        };
        self.stop_live(guild_id).await;
        self.state.pop_front(self.bot, guild_id.get());
        if is_premature_end(elapsed.as_secs_f64(), expected) {
            warn!(
                bot = self.bot.name(),
                "[perf] ERRO: faixa '{}' terminou em {:?} (esperado {:?}s) — ffmpeg falhou?",
                title,
                elapsed,
                expected
            );
            // Nunca sair em silêncio: avisa no canal de texto.
            let _ = text_channel
                .say(
                    &self.http,
                    format!(
                        "❌ A faixa \"{title}\" falhou antes de tocar (durou {d:.1}s). Tente de novo ou outra música.",
                        d = elapsed.as_secs_f64()
                    ),
                )
                .await;
            // Continua a fila (se houver próxima) em vez de sair mudo.
            if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
                crate::voice::leave_channel(&self.songbird, guild_id).await;
            } else if let Err(e) = self
                .start_current(guild_id, channel_id, text_channel, Instant::now())
                .await
            {
                warn!("falha ao avançar fila após erro: {e:#}");
            }
            return;
        }
        if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
            crate::voice::leave_channel(&self.songbird, guild_id).await;
            info!("[perf] fila esgotada — saiu do canal");
            return;
        }
        if let Err(e) = self
            .start_current(guild_id, channel_id, text_channel, Instant::now())
            .await
        {
            warn!("falha ao avançar fila: {e:#}");
        }
    }

    /// `skip`: mata a faixa atual e avança. Retorna `true` se havia algo.
    pub async fn skip(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
    ) -> Result<bool> {
        if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
            return Ok(false);
        }
        // Bump invalida o End da faixa antiga que vai chegar logo depois.
        self.state.bump_generation(self.bot, guild_id.get());
        self.stop_live(guild_id).await;
        self.state.pop_front(self.bot, guild_id.get());
        if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
            crate::voice::leave_channel(&self.songbird, guild_id).await;
            return Ok(true);
        }
        self.start_current(guild_id, channel_id, text_channel, Instant::now())
            .await?;
        Ok(true)
    }

    /// `stop`: limpa a fila, mata processos, sai do canal.
    pub async fn stop(&self, guild_id: GuildId) -> Result<usize> {
        self.state.bump_generation(self.bot, guild_id.get());
        self.stop_live(guild_id).await;
        let n = self.state.clear(self.bot, guild_id.get());
        crate::voice::leave_channel(&self.songbird, guild_id).await;
        Ok(n)
    }

    pub async fn pause(&self, guild_id: GuildId) -> bool {
        let live = Self::live_guard();
        let live = live.lock().await;
        live.get(&guild_id.get())
            .map(|l| l.handle.pause().is_ok())
            .unwrap_or(false)
    }

    pub async fn resume(&self, guild_id: GuildId) -> bool {
        let live = Self::live_guard();
        let live = live.lock().await;
        live.get(&guild_id.get())
            .map(|l| l.handle.play().is_ok())
            .unwrap_or(false)
    }

    /// Foto da fila para `!queue`.
    #[must_use]
    pub fn queue_snapshot(&self, guild_id: GuildId) -> Vec<QueueTrack> {
        self.state.snapshot(self.bot, guild_id.get())
    }

    async fn stop_live(&self, guild_id: GuildId) {
        let live = Self::live_guard();
        let mut live = live.lock().await;
        if let Some(mut l) = live.remove(&guild_id.get()) {
            let _ = l.handle.stop();
            l.guard.kill_now().await;
        }
    }

    /// Geração ao-vivo (para testes).
    pub async fn live_generation(&self, guild_id: GuildId) -> Option<u64> {
        Self::live_guard()
            .lock()
            .await
            .get(&guild_id.get())
            .map(|l| l.generation)
    }
}

/// Resultado do `play` (resposta ao usuário).
pub enum PlayOutcome {
    Started,
    Queued { position: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premature_end_cases() {
        // Fim natural: tocou mais de 2 s.
        assert!(!is_premature_end(5.0, Some(213.0)));
        assert!(!is_premature_end(2.0, Some(213.0)));
        // Faixa curta de verdade (< 2 s): fim natural.
        assert!(!is_premature_end(1.5, Some(1.5)));
        // Erro: deveria durar minutos mas acabou em ms (ffmpeg falhou).
        assert!(is_premature_end(0.3, Some(213.0)));
        assert!(is_premature_end(0.0, Some(182.0)));
        // Erro: duração desconhecida (live?) mas morreu no primeiro segundo.
        assert!(is_premature_end(0.8, None));
        // Passou de 2 s mesmo sem duração conhecida: fim natural.
        assert!(!is_premature_end(3.0, None));
    }
}
