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
use serenity::builder::EditMessage;
use serenity::http::Http;
use serenity::model::id::{ChannelId, GuildId, MessageId};
use songbird::events::{Event, EventContext, TrackEvent};
use songbird::input::RawAdapter;
use songbird::tracks::{Track, TrackHandle};
use songbird::{EventHandler as SongbirdEventHandler, Songbird};
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, info, warn};

/// Semáforo de resolução: UM yt-dlp por vez por processo (o Pi satura com o
/// challenge a 175% CPU; 2+ simultâneos degradam todos). `acquire` com o
/// timeout do yt-dlp; a Fase 2 dará prioridade ao pedido do usuário.
/// Usa o MESMO semáforo do `resolve.rs` (item 7: unificado).
pub(crate) fn resolve_semaphore() -> &'static Semaphore {
    crate::resolve::resolve_semaphore()
}

/// Exposto só para teste: prova que player e resolve compartilham o semáforo.
#[cfg(test)]
pub(crate) fn resolve_semaphore_for_test() -> &'static Semaphore {
    resolve_semaphore()
}

use crate::audio::source::AudioFx;
use crate::audio::{AudioSource, ChildGuard, LiveGains};
use crate::config::BotId;
use crate::resolve::{resolve_track, ResolvedTrack};
use crate::state::{PlaybackState, Track as QueueTrack};

// URLs diretas YouTube/googlevideo: medido ~21600s (6h) de TTL via param `expire`.
// Prefetch conservador: 10min antes do fim (ou logo no início para faixas curtas).
const PREFETCH_URL_TTL_SECS: u64 = 21_600;
const PREFETCH_TRIGGER_SECS: u64 = 600;

#[derive(Clone)]
struct Prefetched {
    query: String,
    resolved: ResolvedTrack,
    at: Instant,
}

/// Estado vivo de reprodução (fora da fila pura): processos + handle.
struct LivePlayback {
    guard: ChildGuard,
    handle: TrackHandle,
    #[allow(dead_code)]
    gains: Arc<LiveGains>,
    generation: u64,
    started_at: Instant,
    started_wall: Instant,
    paused_accum: std::time::Duration,
    paused_at: Option<Instant>,
    track_title: String,
    expected_duration: Option<f64>,
    panel_channel: ChannelId,
    panel_message: Option<MessageId>,
    seek_offset: u64,
    #[allow(dead_code)]
    fx: AudioFx,
}

/// Faixa que terminou em menos que isso sem ter produzido áudio = erro,
/// não "fim natural". O ffmpeg que falha ao abrir a URL (watch URL,
/// 403, rede) fecha o stdout em ms; o symphonia vê EOF e o songbird
/// dispara End — sem este guarda, o bot sairia do canal em silêncio.
pub const MIN_PLAY_SECONDS: f64 = 2.0;

/// Decide se o watchdog deve reiniciar a faixa (não iniciou em 20 s).
/// Pura para teste. `paused=true` → NÃO reinicia (item 5: pausar não é travar).
#[must_use]
pub fn should_restart_watchdog(playing: bool, paused: bool, elapsed_secs: f64) -> bool {
    if paused {
        return false;
    }
    !(playing && elapsed_secs >= MIN_PLAY_SECONDS)
}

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

struct AutoplayFill {
    gen: u64,
    done: Arc<tokio::sync::Notify>,
}

/// Item 4: locks por guild. `HashMap<guild, Arc<tokio::Mutex<()>>>`.
/// Adquirido só na fronteira (play/skip/stop/restart/seek/on_track_end);
/// `start_current` nunca o segura durante awaits longos.
#[derive(Default)]
struct GuildLocks {
    map: std::sync::Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
}

impl GuildLocks {
    fn new() -> Self {
        Self::default()
    }

    /// Lock (ou try_lock) por guild, criando se necessário.
    fn lock(&self, guild: u64) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.map.lock().expect("guild_locks mutex");
        map.entry(guild)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

/// Mapa de painéis "Tocando Agora" por guild (usado no `panel_guard`).
type PanelMap = Arc<Mutex<HashMap<u64, (ChannelId, MessageId)>>>;

/// Motor: um por processo (partilhado entre guilds do MESMO bot).
pub struct PlayerEngine {
    bot: BotId,
    songbird: Arc<Songbird>,
    http: Arc<Http>,
    state: PlaybackState,
    autoplay_fill: Mutex<HashMap<u64, AutoplayFill>>,
    guild_locks: GuildLocks,
    /// Item 2 (teste): conta `start_current` que passaram da checagem de geração.
    /// Por instância (não global) para não contaminar testes paralelos.
    #[cfg(test)]
    start_current_passed: Arc<std::sync::atomic::AtomicUsize>,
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
            autoplay_fill: Mutex::new(HashMap::new()),
            guild_locks: GuildLocks::new(),
            #[cfg(test)]
            start_current_passed: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }

    #[must_use]
    pub fn bot_id(&self) -> BotId {
        self.bot
    }

    fn live_guard() -> Arc<Mutex<HashMap<u64, LivePlayback>>> {
        use std::sync::OnceLock;
        static LIVE: OnceLock<Arc<Mutex<HashMap<u64, LivePlayback>>>> = OnceLock::new();
        LIVE.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
            .clone()
    }

    /// Painel "Tocando Agora" por guild, separado do `live` para sobreviver ao
    /// `stop_live` da transição de faixa — assim o embed é editado, não duplicado.
    fn panel_guard() -> PanelMap {
        use std::sync::OnceLock;
        static PANELS: OnceLock<PanelMap> = OnceLock::new();
        PANELS
            .get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
            .clone()
    }

    fn prefetch_guard() -> Arc<Mutex<HashMap<u64, Prefetched>>> {
        use std::sync::OnceLock;
        static PF: OnceLock<Arc<Mutex<HashMap<u64, Prefetched>>>> = OnceLock::new();
        PF.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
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
        self.play_inner(
            guild_id,
            channel_id,
            text_channel,
            query,
            requested_by,
            false,
        )
        .await
    }

    pub async fn playnext(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        query: String,
        requested_by: String,
    ) -> Result<PlayOutcome> {
        self.play_inner(
            guild_id,
            channel_id,
            text_channel,
            query,
            requested_by,
            true,
        )
        .await
    }

    async fn play_inner(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        query: String,
        requested_by: String,
        front: bool,
    ) -> Result<PlayOutcome> {
        let t_cmd = Instant::now();
        let track = QueueTrack::pending(&query, &requested_by);
        // Item 4: `was_empty` vem atômico do push (mesmo lock do state).
        let (pos, was_empty) = if front {
            let was_empty = self.state.snapshot(self.bot, guild_id.get()).is_empty();
            if !was_empty {
                let pos = self
                    .state
                    .insert_after_current(self.bot, guild_id.get(), track)
                    .context("fila cheia (500)")?;
                (pos, false)
            } else {
                let (pos, we) = self
                    .state
                    .push(self.bot, guild_id.get(), track)
                    .context("fila cheia (500)")?;
                (pos, we)
            }
        } else {
            self.state
                .push(self.bot, guild_id.get(), track)
                .context("fila cheia (500)")?
        };
        info!(
            bot = self.bot.name(),
            "[perf] comando recebido: play query={query:?} pos={pos} front={front}"
        );

        if !was_empty {
            if pos == 2 {
                self.maybe_prefetch_next(
                    guild_id.get(),
                    self.state.generation(self.bot, guild_id.get()),
                );
            }
            return Ok(PlayOutcome::Queued { position: pos });
        }
        if let Err(e) = self
            .start_current(
                guild_id,
                channel_id,
                text_channel,
                t_cmd,
                0,
                true,
                self.state.generation(self.bot, guild_id.get()),
            )
            .await
        {
            let snap = self.state.snapshot(self.bot, guild_id.get());
            if snap.len() == 1 && snap[0].query == query {
                self.state.pop_front(self.bot, guild_id.get());
            }
            return Err(e);
        }
        Ok(PlayOutcome::Started)
    }

    /// Inicia a faixa atual (`queue[0]`): join + resolve em paralelo, depois
    /// ffmpeg na URL direta. End precoce (< 2 s) vira erro com mensagem.
    /// `gen` vem do bump da chamada (item 2): não é relido após o lock.
    #[allow(clippy::too_many_arguments)]
    async fn start_current(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        t_cmd: Instant,
        seek_secs: u64,
        new_track: bool,
        gen: u64,
    ) -> Result<()> {
        let cur = self
            .state
            .snapshot(self.bot, guild_id.get())
            .into_iter()
            .next()
            .context("fila vazia ao iniciar")?;
        // Item 4: se a geração mudar durante awaits longos, aborta sem tocar.
        // (join/resolve/ffmpeg rodam SEM o lock da guild; skip/stop bumpam a gen.)
        // Checagem no topo: geração já pode ter mudado (ex.: restart concorrente).
        if self.state.generation(self.bot, guild_id.get()) != gen {
            info!("[perf] start_current abortado: geração já mudou no topo");
            return Ok(());
        }
        #[cfg(test)]
        self.start_current_passed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        // 1) Join + resolve em paralelo. Prefetch aproveita URL já resolvida.
        let t_join = Instant::now();
        let prefetched = self.take_prefetched(guild_id.get(), &cur.query).await;
        let (join_res, resolved) = if let Some(p) = prefetched {
            let join_res =
                crate::voice::join_channel(&self.songbird, self.bot, guild_id, channel_id).await;
            info!("[perf] usando prefetch para {:?}", cur.query);
            (join_res, p)
        } else {
            // resolve_track já tem semáforo global + timeout próprio; retry 1x aqui.
            let (join_res, resolve_res) = tokio::join!(
                crate::voice::join_channel(&self.songbird, self.bot, guild_id, channel_id),
                async {
                    match resolve_track(&cur.query, &cur.requested_by).await {
                        Ok(r) => Ok(r),
                        Err(e) => {
                            warn!("[perf] resolve falhou, retry 1x: {e:#}");
                            resolve_track(&cur.query, &cur.requested_by).await
                        }
                    }
                }
            );
            (join_res, resolve_res?)
        };
        let handler_lock = join_res?;
        // Geração mudou durante join/resolve? Aborta (descarta handler_lock).
        if self.state.generation(self.bot, guild_id.get()) != gen {
            info!("[perf] start_current abortado: geração mudou após join/resolve");
            return Ok(());
        }
        info!(
            "[perf] join concluído em {:?} (desde comando: {:?})",
            t_join.elapsed(),
            t_cmd.elapsed()
        );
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
        // Atualiza painel com metadados resolvidos.
        let (pch, pmsg, pelapsed, ppaused) = {
            let live = Self::live_guard();
            let live = live.lock().await;
            live.get(&guild_id.get())
                .map(|l| {
                    (
                        l.panel_channel,
                        l.panel_message,
                        Self::elapsed_now(l),
                        l.paused_at.is_some(),
                    )
                })
                .unwrap_or((text_channel, None, seek_secs as f64, false))
        };
        Self::update_panel(
            &self.http,
            &self.state,
            self.bot,
            guild_id.get(),
            pch,
            pmsg,
            pelapsed,
            ppaused,
        )
        .await;
        let (stream_url, headers) = match &resolved.stream {
            Some(s) => (s.url.clone(), s.headers.clone()),
            None => (resolved.track.url.clone(), None),
        };

        // 2) ffmpeg (URL direta + headers) → AudioSource → RawAdapter → play.
        let t_stream = Instant::now();
        let fx = AudioFx::from_state(self.state.nightcore_rate(self.bot, guild_id.get()));
        let af = fx.ffmpeg_af();
        let (stdout, guard) = match crate::audio::source::spawn_ffmpeg(
            &stream_url,
            headers.as_deref(),
            seek_secs,
            af.as_deref(),
        ) {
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
                    let af2 =
                        AudioFx::from_state(self.state.nightcore_rate(self.bot, guild_id.get()))
                            .ffmpeg_af();
                    let (yt, out, ff) = crate::audio::source::spawn_fallback(
                        &resolved.track.url,
                        seek_secs,
                        af2.as_deref(),
                    )?;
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
        gains.set_bass_db(self.state.bass_db(self.bot, guild_id.get()));
        let source = AudioSource::new(stdout, gains.clone());
        let adapter = RawAdapter::new(source, 48_000, 2);
        let input = songbird::input::Input::from(adapter);
        let songbird_track = Track::from(input);
        info!(
            "[perf] primeiro PCM enfileirado em {:?}",
            t_stream.elapsed()
        );
        // Geração mudou durante spawn do ffmpeg? Aborta (guard mata o ffmpeg no drop).
        if self.state.generation(self.bot, guild_id.get()) != gen {
            info!("[perf] start_current abortado: geração mudou após spawn ffmpeg");
            drop(guard);
            return Ok(());
        }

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

        // Painel (HTTP) roda FORA do lock global do live (item 3).
        let old = Self::panel_guard()
            .lock()
            .await
            .remove(&guild_id.get())
            .filter(|(ch, _)| *ch == text_channel)
            .map(|(_, mid)| mid);
        let panel_message = if new_track {
            // Faixa nova: apaga o painel antigo e reenvia (mensagem fresca no rodapé).
            Self::send_panel(
                &self.http,
                &self.state,
                self.bot,
                guild_id.get(),
                text_channel,
                old,
                seek_secs as f64,
                false,
            )
            .await
        } else {
            // Mesma faixa (restart/seek/nightcore): edita o painel no lugar.
            match old {
                Some(mid) => {
                    let snap = self.state.snapshot(self.bot, guild_id.get());
                    let reused = if let Some(track) = snap.first() {
                        let flags = Self::panel_flags(&self.state, self.bot, guild_id.get());
                        let edit =
                            crate::ui::now_playing_edit(track, seek_secs as f64, &flags, false);
                        text_channel
                            .edit_message(&self.http, mid, edit)
                            .await
                            .is_ok()
                    } else {
                        false
                    };
                    if reused {
                        Some(mid)
                    } else {
                        let _ = self.http.delete_message(text_channel, mid, None).await;
                        Self::send_panel(
                            &self.http,
                            &self.state,
                            self.bot,
                            guild_id.get(),
                            text_channel,
                            None,
                            seek_secs as f64,
                            false,
                        )
                        .await
                    }
                }
                None => {
                    Self::send_panel(
                        &self.http,
                        &self.state,
                        self.bot,
                        guild_id.get(),
                        text_channel,
                        None,
                        seek_secs as f64,
                        false,
                    )
                    .await
                }
            }
        };
        // Commit sob lock curto (sem I/O dentro).
        {
            let live = Self::live_guard();
            let mut live = live.lock().await;
            live.insert(
                guild_id.get(),
                LivePlayback {
                    started_at: Instant::now(),
                    started_wall: Instant::now(),
                    paused_accum: std::time::Duration::ZERO,
                    paused_at: None,
                    track_title: resolved.track.title.clone(),
                    expected_duration: resolved.track.duration,
                    guard,
                    handle,
                    gains,
                    generation: gen,
                    panel_channel: text_channel,
                    panel_message,
                    seek_offset: seek_secs,
                    fx,
                },
            );
        }
        self.state
            .push_recent(self.bot, guild_id.get(), cur.query.clone());
        let eng = Arc::clone(self);
        tokio::spawn(async move {
            eng.panel_ticker(guild_id, gen).await;
        });
        self.maybe_prefetch_next(guild_id.get(), gen);
        self.maybe_start_autoplay_fill(guild_id, gen);
        self.watchdog_start(guild_id, channel_id, text_channel, gen);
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
        // Item 4: lock da guild; re-checa geração DEPOIS de adquirir.
        let lock = self.guild_locks.lock(guild_id.get());
        let (elapsed, title, expected, cur_query, cur_url, premature) = {
            let _g = lock.lock().await;
            let cur_gen = self.state.generation(self.bot, guild_id.get());
            if cur_gen != gen {
                info!("[perf] End ignorado (gen velha {gen} != atual {cur_gen})");
                return;
            }
            // Captura dados do live ANTES do stop (para a mensagem de erro/autoplay).
            let (elapsed, title, expected, cur_query, cur_url) = {
                let live = Self::live_guard();
                let live = live.lock().await;
                let cur = self
                    .state
                    .snapshot(self.bot, guild_id.get())
                    .first()
                    .cloned();
                let (cur_q, cur_u) = cur
                    .map(|t| (t.query.clone(), t.url.clone()))
                    .unwrap_or_default();
                match live.get(&guild_id.get()) {
                    Some(l) => (
                        l.started_at.elapsed(),
                        l.track_title.clone(),
                        l.expected_duration,
                        cur_q,
                        cur_u,
                    ),
                    None => (
                        std::time::Duration::from_secs(999),
                        String::new(),
                        None,
                        cur_q,
                        cur_u,
                    ),
                }
            };
            self.stop_live(guild_id).await;
            let premature = is_premature_end(elapsed.as_secs_f64(), expected);
            let loop_on = self.state.loop_enabled(self.bot, guild_id.get());
            if premature {
                self.state.pop_front(self.bot, guild_id.get());
            } else if loop_on {
                // loop: mantém queue[0]
            } else {
                self.state.pop_front(self.bot, guild_id.get());
            }
            debug!(
                bot = self.bot.name(),
                guild = guild_id.get(),
                gen,
                premature,
                loop = loop_on,
                queue_len = self.state.snapshot(self.bot, guild_id.get()).len(),
                "on_track_end: decisão (loop/avançar/fim precoce)"
            );
            (elapsed, title, expected, cur_query, cur_url, premature)
        }; // _g drop → lock da guild liberado antes de start_current
        if premature {
            warn!(
                bot = self.bot.name(),
                "[perf] ERRO: faixa '{}' terminou em {:?} (esperado {:?}s) — ffmpeg falhou?",
                title,
                elapsed,
                expected
            );
            let _ = text_channel
                .say(
                    &self.http,
                    format!(
                        "❌ A faixa \"{title}\" falhou antes de tocar (durou {d:.1}s). Tente de novo ou outra música.",
                        d = elapsed.as_secs_f64()
                    ),
                )
                .await;
        }

        if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
            if self.state.autoplay_enabled(self.bot, guild_id.get()) {
                self.wait_autoplay_fill(guild_id, std::time::Duration::from_secs(30))
                    .await;
                let empty = self.state.snapshot(self.bot, guild_id.get()).is_empty();
                if empty
                    && self
                        .autoplay_enqueue(guild_id, &title, &cur_query, &cur_url)
                        .await
                {
                    if let Err(e) = self
                        .start_current(
                            guild_id,
                            channel_id,
                            text_channel,
                            Instant::now(),
                            0,
                            true,
                            gen,
                        )
                        .await
                    {
                        warn!("falha ao iniciar autoplay: {e:#}");
                    }
                    return;
                }
                if !self.state.snapshot(self.bot, guild_id.get()).is_empty() {
                    if let Err(e) = self
                        .start_current(
                            guild_id,
                            channel_id,
                            text_channel,
                            Instant::now(),
                            0,
                            true,
                            gen,
                        )
                        .await
                    {
                        warn!("falha ao iniciar autoplay preenchido: {e:#}");
                    }
                    return;
                }
            }
            info!("[perf] fila esgotada — permanecendo no canal");
            Self::take_and_disable_panel(&self.http, guild_id).await;
            return;
        }
        if let Err(e) = self
            .start_current(
                guild_id,
                channel_id,
                text_channel,
                Instant::now(),
                0,
                true,
                gen,
            )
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
        let snap = self.state.snapshot(self.bot, guild_id.get());
        if snap.is_empty() {
            debug!(
                bot = self.bot.name(),
                guild = guild_id.get(),
                "skip: fila vazia"
            );
            return Ok(false);
        }
        let cur = snap.first().cloned();
        let gen_before = self.state.generation(self.bot, guild_id.get());
        debug!(
            bot = self.bot.name(),
            guild = guild_id.get(),
            gen_before,
            loop = self.state.loop_enabled(self.bot, guild_id.get()),
            queue_len = snap.len(),
            current = cur.as_ref().map(|t| t.title.as_str()).unwrap_or(""),
            next = snap.get(1).map(|t| t.title.as_str()).unwrap_or(""),
            "skip: início"
        );
        // Bump ANTES do lock (item 4): invalida o End velho e aborta start_current.
        let gen = self.state.bump_generation(self.bot, guild_id.get());
        {
            let lock = self.guild_locks.lock(guild_id.get());
            let _g = lock.lock().await;
            self.stop_live(guild_id).await;
            self.state.pop_front(self.bot, guild_id.get());
        }
        debug!(
            bot = self.bot.name(),
            guild = guild_id.get(),
            gen_after = gen,
            queue_len = self.state.snapshot(self.bot, guild_id.get()).len(),
            "skip: após pop_front"
        );
        if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
            if self.state.autoplay_enabled(self.bot, guild_id.get()) {
                self.wait_autoplay_fill(guild_id, std::time::Duration::from_secs(30))
                    .await;
                let empty = self.state.snapshot(self.bot, guild_id.get()).is_empty();
                if let Some(cur) = cur.as_ref() {
                    if empty
                        && self
                            .autoplay_enqueue(guild_id, &cur.title, &cur.query, &cur.url)
                            .await
                    {
                        if let Err(e) = self
                            .start_current(
                                guild_id,
                                channel_id,
                                text_channel,
                                Instant::now(),
                                0,
                                true,
                                gen,
                            )
                            .await
                        {
                            warn!("falha ao iniciar autoplay após skip: {e:#}");
                        }
                        return Ok(true);
                    }
                }
                if !self.state.snapshot(self.bot, guild_id.get()).is_empty() {
                    if let Err(e) = self
                        .start_current(
                            guild_id,
                            channel_id,
                            text_channel,
                            Instant::now(),
                            0,
                            true,
                            gen,
                        )
                        .await
                    {
                        warn!("falha ao iniciar autoplay preenchido após skip: {e:#}");
                    }
                }
            }
            Self::take_and_disable_panel(&self.http, guild_id).await;
            return Ok(true);
        }
        self.start_current(
            guild_id,
            channel_id,
            text_channel,
            Instant::now(),
            0,
            true,
            gen,
        )
        .await?;
        Ok(true)
    }

    /// `stop`: limpa a fila, mata processos, sai do canal.
    pub async fn stop(&self, guild_id: GuildId) -> Result<usize> {
        // Bump ANTES do lock (item 4).
        self.state.bump_generation(self.bot, guild_id.get());
        let n = {
            let lock = self.guild_locks.lock(guild_id.get());
            let _g = lock.lock().await;
            self.stop_live(guild_id).await;
            self.state.clear(self.bot, guild_id.get())
        };
        Self::take_and_disable_panel(&self.http, guild_id).await;
        crate::voice::leave_channel(&self.songbird, guild_id).await;
        Ok(n)
    }

    /// Limpa fila futura mantendo a faixa atual.
    pub fn clear_queue(&self, guild_id: GuildId) -> usize {
        self.state.clear_upcoming(self.bot, guild_id.get())
    }

    pub async fn restart(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
    ) -> Result<bool> {
        if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
            return Ok(false);
        }
        let gen = self.state.bump_generation(self.bot, guild_id.get());
        {
            let lock = self.guild_locks.lock(guild_id.get());
            let _g = lock.lock().await;
            self.stop_live(guild_id).await;
        }
        self.start_current(
            guild_id,
            channel_id,
            text_channel,
            Instant::now(),
            0,
            false,
            gen,
        )
        .await?;
        Ok(true)
    }

    pub async fn seek(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        secs: u64,
    ) -> Result<bool> {
        if self.state.snapshot(self.bot, guild_id.get()).is_empty() {
            return Ok(false);
        }
        let gen = self.state.bump_generation(self.bot, guild_id.get());
        {
            let lock = self.guild_locks.lock(guild_id.get());
            let _g = lock.lock().await;
            self.stop_live(guild_id).await;
        }
        self.start_current(
            guild_id,
            channel_id,
            text_channel,
            Instant::now(),
            secs,
            false,
            gen,
        )
        .await?;
        Ok(true)
    }

    pub async fn set_bass(&self, guild_id: GuildId, db: f32) -> f32 {
        let db = self
            .state
            .set_bass_db(self.bot, guild_id.get(), db.max(0.0));
        let live = Self::live_guard();
        let live = live.lock().await;
        if let Some(l) = live.get(&guild_id.get()) {
            l.gains.set_bass_db(db);
        }
        db
    }

    pub async fn set_nightcore(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        rate: f32,
    ) -> Result<f32> {
        let rate = if rate <= 0.0 {
            1.0
        } else {
            rate.clamp(0.5, 3.0)
        };
        let rate = self
            .state
            .set_nightcore_rate(self.bot, guild_id.get(), rate);
        self.restart_with_fx(guild_id, channel_id, text_channel)
            .await?;
        Ok(rate)
    }

    async fn restart_with_fx(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
    ) -> Result<()> {
        let (elapsed, has_live) = {
            let live = Self::live_guard();
            let live = live.lock().await;
            match live.get(&guild_id.get()) {
                Some(l) => (Self::elapsed_now(l) as u64, true),
                None => (0, false),
            }
        };
        if !has_live {
            return Ok(());
        }
        // Bump ANTES do lock (item 4); stop_live sob lock; start_current fora.
        let gen = self.state.bump_generation(self.bot, guild_id.get());
        {
            let lock = self.guild_locks.lock(guild_id.get());
            let _g = lock.lock().await;
            self.stop_live(guild_id).await;
        }
        self.start_current(
            guild_id,
            channel_id,
            text_channel,
            Instant::now(),
            elapsed,
            false,
            gen,
        )
        .await
    }

    pub async fn is_paused(&self, guild_id: GuildId) -> bool {
        let live = Self::live_guard();
        let live = live.lock().await;
        live.get(&guild_id.get())
            .is_some_and(|l| l.paused_at.is_some())
    }

    pub async fn pause(&self, guild_id: GuildId) -> bool {
        let live = Self::live_guard();
        let mut live = live.lock().await;
        let Some(l) = live.get_mut(&guild_id.get()) else {
            return false;
        };
        let ok = l.handle.pause().is_ok();
        if ok && l.paused_at.is_none() {
            l.paused_at = Some(Instant::now());
            let (ch, msg, elapsed) = (l.panel_channel, l.panel_message, Self::elapsed_now(l));
            drop(live);
            Self::update_panel(
                &self.http,
                &self.state,
                self.bot,
                guild_id.get(),
                ch,
                msg,
                elapsed,
                true,
            )
            .await;
        }
        ok
    }

    pub async fn resume(&self, guild_id: GuildId) -> bool {
        let live = Self::live_guard();
        let mut live = live.lock().await;
        let Some(l) = live.get_mut(&guild_id.get()) else {
            return false;
        };
        let ok = l.handle.play().is_ok();
        if ok {
            if let Some(paused_at) = l.paused_at.take() {
                l.paused_accum += paused_at.elapsed();
            }
            let (ch, msg, elapsed) = (l.panel_channel, l.panel_message, Self::elapsed_now(l));
            drop(live);
            Self::update_panel(
                &self.http,
                &self.state,
                self.bot,
                guild_id.get(),
                ch,
                msg,
                elapsed,
                false,
            )
            .await;
        }
        ok
    }

    /// Foto da fila para `!queue`.
    #[must_use]
    pub fn queue_snapshot(&self, guild_id: GuildId) -> Vec<QueueTrack> {
        self.state.snapshot(self.bot, guild_id.get())
    }

    #[must_use]
    pub fn remove(&self, guild_id: GuildId, pos: usize) -> Option<QueueTrack> {
        self.state.remove_at(self.bot, guild_id.get(), pos)
    }

    #[must_use]
    pub fn move_queue(&self, guild_id: GuildId, from: usize, to: usize) -> Option<String> {
        self.state.move_next(self.bot, guild_id.get(), from, to)
    }

    #[must_use]
    pub fn shuffle(&self, guild_id: GuildId) -> bool {
        self.state.shuffle_next(self.bot, guild_id.get())
    }

    #[must_use]
    pub fn toggle_loop(&self, guild_id: GuildId) -> bool {
        self.state.toggle_loop(self.bot, guild_id.get())
    }

    #[must_use]
    pub fn loop_enabled(&self, guild_id: GuildId) -> bool {
        self.state.loop_enabled(self.bot, guild_id.get())
    }

    pub fn toggle_autoplay(self: &Arc<Self>, guild_id: GuildId) -> bool {
        let on = self.state.toggle_autoplay(self.bot, guild_id.get());
        if on {
            let gen = self.state.generation(self.bot, guild_id.get());
            self.maybe_start_autoplay_fill(guild_id, gen);
        } else {
            let gid = guild_id.get();
            let eng = Arc::clone(self);
            tokio::spawn(async move {
                eng.autoplay_fill.lock().await.remove(&gid);
            });
        }
        on
    }

    #[must_use]
    pub fn autoplay_enabled(&self, guild_id: GuildId) -> bool {
        self.state.autoplay_enabled(self.bot, guild_id.get())
    }

    pub async fn enqueue_tracks(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        tracks: Vec<QueueTrack>,
    ) -> Result<usize> {
        self.enqueue_tracks_inner(guild_id, channel_id, text_channel, tracks, false)
            .await
    }

    pub async fn enqueue_tracks_next(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        tracks: Vec<QueueTrack>,
    ) -> Result<usize> {
        self.enqueue_tracks_inner(guild_id, channel_id, text_channel, tracks, true)
            .await
    }

    async fn enqueue_tracks_inner(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        mut tracks: Vec<QueueTrack>,
        front: bool,
    ) -> Result<usize> {
        anyhow::ensure!(!tracks.is_empty(), "nenhuma faixa para enfileirar");
        let was_empty = self.state.snapshot(self.bot, guild_id.get()).is_empty();
        let mut added = 0usize;
        if front && !was_empty {
            for t in tracks.drain(..).rev() {
                if self
                    .state
                    .insert_after_current(self.bot, guild_id.get(), t)
                    .is_some()
                {
                    added += 1;
                }
            }
        } else {
            for t in tracks.drain(..) {
                if self.state.push(self.bot, guild_id.get(), t).is_some() {
                    added += 1;
                }
            }
        }
        anyhow::ensure!(added > 0, "fila cheia (500)");
        if was_empty {
            let gen = self.state.generation(self.bot, guild_id.get());
            self.start_current(
                guild_id,
                channel_id,
                text_channel,
                Instant::now(),
                0,
                true,
                gen,
            )
            .await?;
        } else {
            let gen = self.state.generation(self.bot, guild_id.get());
            self.maybe_prefetch_next(guild_id.get(), gen);
        }
        Ok(added)
    }

    fn elapsed_now(l: &LivePlayback) -> f64 {
        let mut paused = l.paused_accum;
        if let Some(p) = l.paused_at {
            paused += p.elapsed();
        }
        l.seek_offset as f64
            + l.started_wall
                .elapsed()
                .saturating_sub(paused)
                .as_secs_f64()
    }

    fn remaining_secs(&self, guild_id: u64) -> Option<f64> {
        let live = Self::live_guard();
        let live = live.try_lock().ok()?;
        let l = live.get(&guild_id)?;
        let dur = l.expected_duration?;
        Some((dur - Self::elapsed_now(l)).max(0.0))
    }

    async fn take_prefetched(&self, guild_id: u64, query: &str) -> Option<ResolvedTrack> {
        let pf_guard = Self::prefetch_guard();
        let mut pf = pf_guard.lock().await;
        let p = pf.get(&guild_id)?;
        if p.query != query {
            return None;
        }
        if p.at.elapsed().as_secs() >= PREFETCH_URL_TTL_SECS {
            pf.remove(&guild_id);
            return None;
        }
        Some(pf.remove(&guild_id)?.resolved)
    }

    fn maybe_prefetch_next(self: &Arc<Self>, guild_id: u64, gen: u64) {
        let snap = self.state.snapshot(self.bot, guild_id);
        if snap.len() < 2 {
            return;
        }
        let next = snap[1].clone();
        let eng = Arc::clone(self);
        tokio::spawn(async move {
            if eng.state.generation(eng.bot, guild_id) != gen {
                return;
            }
            {
                let pf_guard = Self::prefetch_guard();
                let pf = pf_guard.lock().await;
                if let Some(p) = pf.get(&guild_id) {
                    if p.query == next.query && p.at.elapsed().as_secs() < PREFETCH_URL_TTL_SECS {
                        return;
                    }
                }
            }
            // try_acquire: não bloqueia play/skip do usuário; se ocupado, tenta depois.
            let Ok(_permit) = resolve_semaphore().try_acquire() else {
                let eng2 = Arc::clone(&eng);
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    eng2.maybe_prefetch_next(guild_id, gen);
                });
                return;
            };
            if eng.state.generation(eng.bot, guild_id) != gen {
                return;
            }
            let snap = eng.state.snapshot(eng.bot, guild_id);
            if !snap.get(1).is_some_and(|t| t.query == next.query) {
                return;
            }
            info!("[perf] prefetch iniciando: {:?}", next.query);
            match crate::resolve::resolve_track_inner(&next.query, &next.requested_by).await {
                Ok(resolved) => {
                    if eng.state.generation(eng.bot, guild_id) != gen {
                        return;
                    }
                    let snap = eng.state.snapshot(eng.bot, guild_id);
                    if snap.get(1).is_some_and(|t| t.query == next.query) {
                        info!("[perf] prefetch pronto: {:?}", next.query);
                        let pf_guard = Self::prefetch_guard();
                        pf_guard.lock().await.insert(
                            guild_id,
                            Prefetched {
                                query: next.query,
                                resolved,
                                at: Instant::now(),
                            },
                        );
                    }
                }
                Err(e) => warn!("[perf] prefetch falhou: {e:#}"),
            }
        });
    }

    fn panel_flags(state: &PlaybackState, bot: BotId, guild_id: u64) -> crate::ui::PanelFlags {
        crate::ui::PanelFlags {
            autoplay: state.autoplay_enabled(bot, guild_id),
            loop_enabled: state.loop_enabled(bot, guild_id),
            bass_db: state.bass_db(bot, guild_id),
            nightcore: state.nightcore_rate(bot, guild_id),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_panel(
        http: &Arc<Http>,
        state: &PlaybackState,
        bot: BotId,
        guild_id: u64,
        channel: ChannelId,
        old: Option<MessageId>,
        elapsed: f64,
        paused: bool,
    ) -> Option<MessageId> {
        let snap = state.snapshot(bot, guild_id);
        let track = snap.first()?;
        let flags = Self::panel_flags(state, bot, guild_id);
        let msg = crate::ui::now_playing_message(track, elapsed, &flags, paused);
        let sent = channel.send_message(http, msg).await.ok()?;
        if let Some(old_id) = old.filter(|o| *o != sent.id) {
            let _ = channel.delete_message(http, old_id).await;
        }
        Some(sent.id)
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_panel(
        http: &Arc<Http>,
        state: &PlaybackState,
        bot: BotId,
        guild_id: u64,
        channel: ChannelId,
        msg: Option<MessageId>,
        elapsed: f64,
        paused: bool,
    ) {
        let Some(msg_id) = msg else { return };
        let snap = state.snapshot(bot, guild_id);
        let Some(track) = snap.first() else { return };
        let flags = Self::panel_flags(state, bot, guild_id);
        let edit = crate::ui::now_playing_edit(track, elapsed, &flags, paused);
        let _ = channel.edit_message(http, msg_id, edit).await;
    }

    async fn disable_panel(http: &Arc<Http>, channel: ChannelId, msg: Option<MessageId>) {
        let Some(msg_id) = msg else { return };
        let edit = EditMessage::new().components(Vec::new());
        let _ = channel.edit_message(http, msg_id, edit).await;
    }

    /// Fim de reprodução sem próxima faixa: tira os botões do painel guardado.
    async fn take_and_disable_panel(http: &Arc<Http>, guild_id: GuildId) {
        let taken = Self::panel_guard().lock().await.remove(&guild_id.get());
        if let Some((ch, mid)) = taken {
            Self::disable_panel(http, ch, Some(mid)).await;
        }
    }

    fn autoplay_seeds(
        &self,
        guild_id: GuildId,
        title: &str,
        query: &str,
        url: &str,
    ) -> Vec<QueueTrack> {
        let snap = self.state.snapshot(self.bot, guild_id.get());
        let mut seed_keys: Vec<String> = Vec::new();
        let mut push_key = |q: &str, u: &str| {
            let key = if !u.is_empty() {
                u.to_string()
            } else {
                q.to_string()
            };
            if !key.is_empty() && !seed_keys.iter().any(|k| k == &key) {
                seed_keys.push(key);
            }
        };
        push_key(query, url);
        for t in snap.iter().take(5) {
            push_key(&t.query, &t.url);
        }
        for q in self
            .state
            .recent_queries(self.bot, guild_id.get())
            .into_iter()
            .rev()
            .take(5)
        {
            if !seed_keys.iter().any(|k| k == &q) {
                seed_keys.push(q);
            }
        }

        let mut seeds = Vec::new();
        let mut cur = snap
            .first()
            .cloned()
            .unwrap_or_else(|| QueueTrack::pending(query, "Autoplay"));
        if !title.is_empty() {
            cur.title = title.to_string();
        }
        if !query.is_empty() {
            cur.query = query.to_string();
        }
        if !url.is_empty() {
            cur.url = url.to_string();
        }
        seeds.push(cur);
        for key in seed_keys.into_iter().skip(1).take(4) {
            let mut t = QueueTrack::pending(&key, "Autoplay");
            if key.starts_with("http") {
                t.url = key.clone();
                t.title.clear();
            }
            seeds.push(t);
        }
        seeds
    }

    async fn autoplay_enqueue(
        &self,
        guild_id: GuildId,
        title: &str,
        query: &str,
        url: &str,
    ) -> bool {
        let seeds = self.autoplay_seeds(guild_id, title, query, url);
        let mut recent = self.state.recent_queries(self.bot, guild_id.get());
        let mut added = 0usize;
        for seed in seeds {
            let related = match crate::resolve::resolve_related(&seed, "Autoplay").await {
                Ok(r) => r,
                Err(e) => {
                    warn!("autoplay: seed '{}' falhou: {e:#}", seed.query);
                    continue;
                }
            };
            for mut t in related {
                let key = if !t.url.is_empty() {
                    t.url.clone()
                } else {
                    t.query.clone()
                };
                if key.is_empty()
                    || recent.iter().any(|q| q == &key)
                    || self
                        .state
                        .snapshot(self.bot, guild_id.get())
                        .iter()
                        .any(|q| q.query == key || (!t.url.is_empty() && q.url == t.url))
                {
                    continue;
                }
                t.requested_by.clear();
                t.query = key.clone();
                recent.push(key.clone());
                self.state.push_recent(self.bot, guild_id.get(), key);
                if self.state.push(self.bot, guild_id.get(), t).is_some() {
                    added += 1;
                }
                if added >= 5 {
                    break;
                }
            }
            if added >= 5 {
                break;
            }
        }
        if added > 0 {
            info!("[autoplay] enfileiradas {added} relacionadas para '{title}'");
        } else {
            warn!("[autoplay] nenhuma relacionada encontrada para '{title}'");
        }
        added > 0
    }

    fn maybe_start_autoplay_fill(self: &Arc<Self>, guild_id: GuildId, gen: u64) {
        let gid = guild_id.get();
        let snap = self.state.snapshot(self.bot, gid);
        if snap.len() != 1 || !self.state.autoplay_enabled(self.bot, gid) {
            return;
        }
        let Some(cur) = snap.first().cloned() else {
            return;
        };
        let eng = Arc::clone(self);
        tokio::spawn(async move {
            let notify = {
                let mut map = eng.autoplay_fill.lock().await;
                if let Some(f) = map.get(&gid) {
                    if f.gen == gen {
                        return;
                    }
                }
                let n = Arc::new(tokio::sync::Notify::new());
                map.insert(
                    gid,
                    AutoplayFill {
                        gen,
                        done: n.clone(),
                    },
                );
                n
            };
            let should = eng.state.generation(eng.bot, gid) == gen
                && eng.state.autoplay_enabled(eng.bot, gid)
                && eng.state.snapshot(eng.bot, gid).len() == 1;
            if should {
                let _ = eng
                    .autoplay_enqueue(guild_id, &cur.title, &cur.query, &cur.url)
                    .await;
            }
            {
                let mut map = eng.autoplay_fill.lock().await;
                if map.get(&gid).is_some_and(|f| f.gen == gen) {
                    map.remove(&gid);
                }
            }
            notify.notify_waiters();
        });
    }

    async fn wait_autoplay_fill(&self, guild_id: GuildId, timeout: std::time::Duration) -> bool {
        let notify = {
            let map = self.autoplay_fill.lock().await;
            map.get(&guild_id.get()).map(|f| f.done.clone())
        };
        let Some(notify) = notify else { return false };
        let _ = tokio::time::timeout(timeout, notify.notified()).await;
        true
    }

    async fn panel_ticker(self: Arc<Self>, guild_id: GuildId, gen: u64) {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
        tick.tick().await; // primeiro tick imediato
        loop {
            tick.tick().await;
            let cur_gen = self.state.generation(self.bot, guild_id.get());
            if cur_gen != gen {
                break;
            }
            let (ch, msg, elapsed, paused, has) = {
                let live = Self::live_guard();
                let live = live.lock().await;
                match live.get(&guild_id.get()) {
                    Some(l) if l.generation == gen => (
                        l.panel_channel,
                        l.panel_message,
                        Self::elapsed_now(l),
                        l.paused_at.is_some(),
                        true,
                    ),
                    _ => (ChannelId::new(1), None, 0.0, false, false),
                }
            };
            if !has {
                break;
            }
            if !paused {
                Self::update_panel(
                    &self.http,
                    &self.state,
                    self.bot,
                    guild_id.get(),
                    ch,
                    msg,
                    elapsed,
                    paused,
                )
                .await;
                let remaining = self.remaining_secs(guild_id.get());
                if remaining
                    .map(|r| r <= PREFETCH_TRIGGER_SECS as f64)
                    .unwrap_or(true)
                {
                    self.maybe_prefetch_next(guild_id.get(), gen);
                }
            }
        }
    }

    fn watchdog_start(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        text_channel: ChannelId,
        gen: u64,
    ) {
        let eng = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            if eng.state.generation(eng.bot, guild_id.get()) != gen {
                return;
            }
            let (handle, started_wall, paused) = {
                let live = Self::live_guard();
                let live = live.lock().await;
                match live.get(&guild_id.get()).filter(|l| l.generation == gen) {
                    Some(l) => (l.handle.clone(), l.started_wall, l.paused_at.is_some()),
                    None => return,
                }
            };
            let playing = matches!(
                handle.get_info().await.map(|i| i.playing),
                Ok(songbird::tracks::PlayMode::Play)
            );
            if !should_restart_watchdog(playing, paused, started_wall.elapsed().as_secs_f64()) {
                return;
            }
            warn!(
                bot = eng.bot.name(),
                "[watchdog] faixa não iniciou em 20s — reiniciando"
            );
            let _ = text_channel
                .say(
                    &eng.http,
                    "⚠️ Faixa demorou para iniciar, tentando novamente...",
                )
                .await;
            let gen = eng.state.bump_generation(eng.bot, guild_id.get());
            eng.stop_live(guild_id).await;
            let eng2 = Arc::clone(&eng);
            tokio::spawn(async move {
                if let Err(e) = eng2
                    .start_current(
                        guild_id,
                        channel_id,
                        text_channel,
                        Instant::now(),
                        0,
                        false,
                        gen,
                    )
                    .await
                {
                    warn!("watchdog retry falhou: {e:#}");
                    let _ = text_channel.say(&eng2.http, format!("❌ {e:#}")).await;
                }
            });
        });
    }

    /// Item 3: remove o `LivePlayback` do mapa sob lock curto e devolve.
    /// O `kill_now` (lento, até 3 s) roda FORA do lock global, em `stop_live`.
    async fn take_live(&self, guild_id: GuildId) -> Option<LivePlayback> {
        let live = Self::live_guard();
        let mut live = live.lock().await;
        live.remove(&guild_id.get())
    }

    async fn stop_live(&self, guild_id: GuildId) {
        if let Some(mut l) = self.take_live(guild_id).await {
            let _ = l.handle.stop();
            // Guarda o painel para a próxima faixa editar (não duplicar embed).
            if let Some(mid) = l.panel_message {
                Self::panel_guard()
                    .lock()
                    .await
                    .insert(guild_id.get(), (l.panel_channel, mid));
            }
            // kill_now (lento) roda SEM o lock global do live.
            l.guard.kill_now().await;
        }
    }

    pub async fn update_panel_for_guild(&self, guild_id: GuildId) {
        let live = Self::live_guard();
        let (ch, msg, elapsed, paused) = {
            let live = live.lock().await;
            let Some(l) = live.get(&guild_id.get()) else {
                return;
            };
            (
                l.panel_channel,
                l.panel_message,
                Self::elapsed_now(l),
                l.paused_at.is_some(),
            )
        };
        Self::update_panel(
            &self.http,
            &self.state,
            self.bot,
            guild_id.get(),
            ch,
            msg,
            elapsed,
            paused,
        )
        .await;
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

    /// Item 5: watchdog NÃO deve reiniciar faixa pausada.
    #[test]
    fn watchdog_respects_pause() {
        // Pausada há 25 s: não reinicia.
        assert!(!should_restart_watchdog(false, true, 25.0));
        // Tocando e pausada: não reinicia.
        assert!(!should_restart_watchdog(true, true, 25.0));
        // Não tocando, não pausada, 25 s: reinicia.
        assert!(should_restart_watchdog(false, false, 25.0));
        // Tocando, não pausada, 5 s: saudável, não reinicia.
        assert!(!should_restart_watchdog(true, false, 5.0));
    }

    /// Item 3: `take_live` devolve o lock global livre (não segura através do
    /// kill lento). Sem mock de ChildGuard: só prova que o lock está livre.
    #[tokio::test]
    async fn take_live_releases_lock_before_returning() {
        use serenity::model::id::GuildId;
        let eng = PlayerEngine::new(
            BotId::Myst1,
            songbird::Songbird::serenity(),
            Arc::new(serenity::http::Http::new("x")),
            PlaybackState::new(),
        );
        // Guild sem live: None.
        assert!(eng.take_live(GuildId::new(1)).await.is_none());
        // Lock global livre imediatamente após take_live devolver.
        let live = PlayerEngine::live_guard();
        let _guard = tokio::time::timeout(std::time::Duration::from_millis(200), live.lock())
            .await
            .expect("lock do live preso após take_live");
    }

    /// Item 4: GuildLocks serializa a mesma guild, não bloqueia guilds diferentes.
    #[tokio::test]
    async fn guild_locks_serialize_same_guild() {
        let locks = GuildLocks::new();
        let l1 = locks.lock(1);
        let l2 = locks.lock(1);
        assert!(Arc::ptr_eq(&l1, &l2), "mesma guild → mesmo mutex");
        let l_other = locks.lock(2);
        assert!(
            !Arc::ptr_eq(&l1, &l_other),
            "guilds diferentes → mutexes diferentes"
        );

        // Serialização: task A segura o lock; task B só entra depois.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let a = {
            let l = l1.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let _g = l.lock().await;
                tx.send("A-entrou").unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                tx.send("A-saiu").unwrap();
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let b = {
            let l = l2.clone();
            tokio::spawn(async move {
                let _g = l.lock().await;
                tx.send("B-entrou").unwrap();
            })
        };
        a.await.unwrap();
        b.await.unwrap();
        let mut order = Vec::new();
        while let Ok(m) = rx.try_recv() {
            order.push(m);
        }
        assert_eq!(
            order,
            vec!["A-entrou", "A-saiu", "B-entrou"],
            "B não pode entrar antes de A sair"
        );
    }

    /// Item 4: push atômico — só um `play` concorrente vê was_empty=true.
    #[test]
    fn push_returns_was_empty_atomically() {
        let s = PlaybackState::new();
        let t = || QueueTrack::pending("q", "u");
        let (p1, e1) = s.push(BotId::Myst1, 1, t()).unwrap();
        assert_eq!(p1, 1);
        assert!(e1, "primeiro push → was_empty=true");
        let (p2, e2) = s.push(BotId::Myst1, 1, t()).unwrap();
        assert_eq!(p2, 2);
        assert!(!e2, "segundo push → was_empty=false");
    }

    /// Item 4: stop termina rápido e descarta a faixa em preparação, mesmo com
    /// start_current "preso" num await longo (que NÃO segura o lock da guild).
    #[tokio::test]
    async fn stop_finishes_fast_while_start_stuck() {
        use serenity::model::id::GuildId;
        let eng = PlayerEngine::new(
            BotId::Myst1,
            songbird::Songbird::serenity(),
            Arc::new(serenity::http::Http::new("x")),
            PlaybackState::new(),
        );
        let gid = GuildId::new(1);
        // Faixa em preparação na fila.
        eng.state
            .push(BotId::Myst1, 1, QueueTrack::pending("q", "u"))
            .unwrap();
        let gen0 = eng.state.generation(BotId::Myst1, 1);

        // "start_current preso": dorme SEM segurar o lock da guild.
        let eng_a = Arc::clone(&eng);
        let a = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            // Ao acordar, a geração mudou → abortaria.
            eng_a.state.generation(BotId::Myst1, 1) != gen0
        });

        // stop: lock da guild → bump gen → stop_live → pop → unlock (rápido).
        let t0 = std::time::Instant::now();
        let eng_s = Arc::clone(&eng);
        let s = tokio::spawn(async move {
            let lock = eng_s.guild_locks.lock(1);
            let _g = lock.lock().await;
            eng_s.state.bump_generation(BotId::Myst1, 1);
            eng_s.stop_live(gid).await;
            eng_s.state.pop_front(BotId::Myst1, 1);
        });
        s.await.unwrap();
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(200),
            "stop demorou {:?}",
            t0.elapsed()
        );
        assert!(
            eng.state.snapshot(BotId::Myst1, 1).is_empty(),
            "faixa em preparação descartada"
        );
        assert!(
            a.await.unwrap(),
            "start_current deve detectar geração mudada"
        );
    }

    /// Item 2: dois restarts concorrentes → um único start_current efetivo.
    /// Cada restart bumpa a geração e passa o gen do bump para start_current;
    /// só o que passar da checagem de geração incrementa o contador (== 1).
    #[tokio::test]
    async fn concurrent_restart_with_fx_single_effective() {
        use serenity::model::id::GuildId;
        let eng = PlayerEngine::new(
            BotId::Myst1,
            songbird::Songbird::serenity(),
            Arc::new(serenity::http::Http::new("x")),
            PlaybackState::new(),
        );
        let gid = GuildId::new(1);
        // Fila não-vazia para start_current passar do snapshot.
        eng.state
            .push(BotId::Myst1, 1, QueueTrack::pending("q", "u"))
            .unwrap();
        // Dois "restart" concorrentes: cada um bumpa e chama start_current com
        // o gen do seu bump. Barreira garante que os DOIS bumps ocorrem antes
        // de qualquer start_current (start_current roda fora do lock da guild).
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let e1 = Arc::clone(&eng);
        let e2 = Arc::clone(&eng);
        let bar1 = Arc::clone(&barrier);
        let bar2 = Arc::clone(&barrier);
        let a = tokio::spawn(async move {
            let g = e1.state.bump_generation(BotId::Myst1, 1);
            bar1.wait().await;
            e1.start_current(
                gid,
                ChannelId::new(2),
                ChannelId::new(3),
                Instant::now(),
                0,
                false,
                g,
            )
            .await
        });
        let b = tokio::spawn(async move {
            let g = e2.state.bump_generation(BotId::Myst1, 1);
            bar2.wait().await;
            e2.start_current(
                gid,
                ChannelId::new(2),
                ChannelId::new(3),
                Instant::now(),
                0,
                false,
                g,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let _ = a.await; // join_channel pode panic (songbird não init) — ok
            let _ = b.await;
        })
        .await
        .expect("start_current concorrente travou");
        let passed = eng
            .start_current_passed
            .load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            passed, 1,
            "só um start_current pode passar da checagem de geração (passou={passed})"
        );
    }
}
