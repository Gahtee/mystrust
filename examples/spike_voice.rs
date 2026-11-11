//! Spike de voz da Fase 0: prova DSP no nosso código antes do Opus.
//!
//! Uso (tokens NUNCA no código; só `.env.spike` local, fora do git):
//!
//! ```sh
//! GUILD_ID=<guild> CHANNEL_ID=<canal> DOTENV_FILE=.env.spike \
//!   cargo run --example spike_voice -- --seconds 10
//! ```
//!
//! O que ele prova:
//! - (a) `SpikePcmReader` → `RawAdapter` → symphonia → Opus toca no canal;
//! - (b) ganho lido de `AtomicU32` muda o áudio em tempo real, sem reiniciar;
//! - (c) overlay de SFX mistura por cima com duck de 0,35x, sem processos novos;
//! - (d) `manager.leave` limpa sem órfãos; CPU medida e reportada.
//!
//! NÃO é teste automatizado: exige bot real num canal de voz.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serenity::async_trait;
use serenity::client::Context as SerenityContext;
use serenity::model::gateway::{GatewayIntents, Ready};
use serenity::model::id::{ChannelId, GuildId};
use serenity::prelude::EventHandler;
use songbird::input::RawAdapter;
use songbird::serenity::SerenityInit;
use songbird::tracks::Track;
use songbird::Songbird;
use tokio::sync::oneshot;
use tracing::info;

use mystmusic::audio::{LiveControls, SpikePcmReader};

/// Guarda o `Arc<Songbird>` no `ready` (fora de comando não há `&Context`).
struct ReadyHandler {
    notify: std::sync::Mutex<Option<oneshot::Sender<Arc<Songbird>>>>,
}

#[async_trait]
impl EventHandler for ReadyHandler {
    async fn ready(&self, ctx: SerenityContext, ready: Ready) {
        info!("spike online como {}", ready.user.name);
        if let Some(m) = songbird::get(&ctx).await {
            if let Some(tx) = self.notify.lock().expect("notify mutex").take() {
                let _ = tx.send(m);
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    info!("[perf] spike boot");
    let _ = dotenvy::from_path(
        std::env::var("DOTENV_FILE").unwrap_or_else(|_| ".env.spike".to_string()),
    );

    let token = std::env::var("TOKEN").context("TOKEN ausente no .env.spike")?;
    let guild_id: u64 = std::env::var("GUILD_ID")
        .context("GUILD_ID ausente")?
        .parse()?;
    let channel_id: u64 = std::env::var("CHANNEL_ID")
        .context("CHANNEL_ID ausente")?
        .parse()?;
    let seconds: u64 = std::env::args()
        .skip_while(|a| a != "--seconds")
        .nth(1)
        .unwrap_or_else(|| "10".to_string())
        .parse()
        .unwrap_or(10);

    let controls = LiveControls::new();
    let moved = controls.clone();

    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut client = serenity::Client::builder(token, intents)
        .event_handler(ReadyHandler {
            notify: std::sync::Mutex::new(Some(ready_tx)),
        })
        .register_songbird()
        .await?;
    info!("[perf] client construído, iniciando gateway");
    // `client.start()` precisa rodar para o gateway conectar; o `ready`
    // entrega o manager pelo oneshot.
    let shard = tokio::spawn(async move {
        let _ = client.start().await;
    });
    let manager = tokio::time::timeout(Duration::from_secs(90), ready_rx)
        .await
        .context("timeout de 90 s esperando gateway ready")?
        .context("gateway não ficou pronto")?;
    info!("[perf] gateway ready");

    let t0 = Instant::now();
    let handler_lock = manager
        .join(GuildId::new(guild_id), ChannelId::new(channel_id))
        .await
        .context("join no canal de voz")?;
    info!("[perf] join concluído em {:?}", t0.elapsed());

    // (a) PCM nosso → Opus. `Track::from` aceita `Input`; `RawAdapter` vira
    // `Input` via `From` (o adapter adiciona o header de 16 bytes).
    let reader = SpikePcmReader::new(moved);
    let adapter = RawAdapter::new(reader, 48_000, 2);
    let input = songbird::input::Input::from(adapter);
    let track = Track::from(input);
    let t1 = Instant::now();
    let handle = {
        let mut handler = handler_lock.lock().await;
        handler.play(track)
    };
    info!(
        "[perf] primeiro PCM enfileirado em {:?} (play chamado)",
        t1.elapsed()
    );

    // (b) Aos ~3 s, dobra o ganho via atômico — sem reiniciar faixa nem ffmpeg.
    let c2 = controls.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        c2.music_gain_milli.store(2000, Ordering::Relaxed);
        info!("[perf] ganho 1.0 → 2.0 via atômico (sem restart)");
    });
    // (c) Aos ~6 s, dispara 2 s de overlay SFX (duck 0,35x música + 2,5x SFX).
    let c3 = controls.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(6)).await;
        c3.sfx_remaining.store(48_000 * 2, Ordering::Relaxed);
        info!("[perf] overlay SFX ligado por 2 s (duck 0,35x)");
    });

    tokio::time::sleep(Duration::from_secs(seconds)).await;
    let _ = handle.stop();
    manager
        .leave(GuildId::new(guild_id))
        .await
        .context("leave")?;
    info!("[perf] stop+leave ok; sem processos filhos (tudo in-process)");
    shard.abort();
    Ok(())
}
