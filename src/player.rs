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
use serenity::model::id::{ChannelId, GuildId};
use songbird::events::{Event, EventContext, TrackEvent};
use songbird::input::RawAdapter;
use songbird::tracks::{Track, TrackHandle};
use songbird::{EventHandler as SongbirdEventHandler, Songbird};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::audio::{AudioSource, ChildGuard, LiveGains};
use crate::config::BotId;
use crate::resolve::resolve_track;
use crate::state::{PlaybackState, Track as QueueTrack};

/// Estado vivo de reprodução (fora da fila pura): processos + handle.
struct LivePlayback {
    guard: ChildGuard,
    handle: TrackHandle,
    #[allow(dead_code)]
    gains: Arc<LiveGains>,
    generation: u64,
}

/// Motor: um por processo (partilhado entre guilds do MESMO bot).
pub struct PlayerEngine {
    bot: BotId,
    songbird: Arc<Songbird>,
    state: PlaybackState,
}

impl PlayerEngine {
    #[must_use]
    pub fn new(bot: BotId, songbird: Arc<Songbird>, state: PlaybackState) -> Arc<Self> {
        Arc::new(Self {
            bot,
            songbird,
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
        self.clone()
            .start_current(guild_id, channel_id, t_cmd)
            .await?;
        Ok(PlayOutcome::Started)
    }

    /// Inicia a faixa atual (`queue[0]`): stream otimista + metadado paralelo.
    async fn start_current(
        self: Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        t_cmd: Instant,
    ) -> Result<()> {
        let cur = self
            .state
            .snapshot(self.bot, guild_id.get())
            .into_iter()
            .next()
            .context("fila vazia ao iniciar")?;
        let gen = self.state.generation(self.bot, guild_id.get());
        // 2) Metadado completo PRIMEIRO (Fase 1: resolve antes do ffmpeg para
        // ter URL direta + headers; o "paralelo" é join||resolve via tasks).
        // O play-com-fila-vazia ainda é rápido: yt-dlp roda junto do join.
        let t_join = Instant::now();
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

        // 3) ffmpeg (URL direta + headers) → AudioSource → RawAdapter → play.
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
        let engine = self.clone();
        struct EndHandler {
            engine: Arc<PlayerEngine>,
            guild_id: GuildId,
            channel_id: ChannelId,
            generation: u64,
        }
        #[serenity::async_trait]
        impl SongbirdEventHandler for EndHandler {
            async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
                let engine = self.engine.clone();
                let gid = self.guild_id;
                let cid = self.channel_id;
                let gen = self.generation;
                tokio::spawn(async move {
                    engine.on_track_end(gid, cid, gen).await;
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
    async fn on_track_end(self: Arc<Self>, guild_id: GuildId, channel_id: ChannelId, gen: u64) {
        let cur_gen = self.state.generation(self.bot, guild_id.get());
        if cur_gen != gen {
            info!("[perf] End ignorado (gen velha {gen} != atual {cur_gen})");
            return;
        }
        self.stop_live(guild_id).await;
        self.state.pop_front(self.bot, guild_id.get());
        if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
            crate::voice::leave_channel(&self.songbird, guild_id).await;
            info!("[perf] fila esgotada — saiu do canal");
            return;
        }
        if let Err(e) = self
            .start_current(guild_id, channel_id, Instant::now())
            .await
        {
            warn!("falha ao avançar fila: {e:#}");
        }
    }

    /// `skip`: mata a faixa atual e avança. Retorna `true` se havia algo.
    pub async fn skip(self: &Arc<Self>, guild_id: GuildId, channel_id: ChannelId) -> Result<bool> {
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
        self.clone()
            .start_current(guild_id, channel_id, Instant::now())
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
