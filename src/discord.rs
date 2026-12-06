//! Roteador de prefixo e ciclo de vida dos clientes Discord.
//!
//! Cada instância tem UM prefixo (`!` no myst1, `.` no myst2); internamente
//! ambos normalizam para a mesma lista de comandos.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use serenity::async_trait;
use serenity::builder::{
    CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage, EditMessage,
};
use serenity::client::Context;
use serenity::model::application::Interaction;
use serenity::model::channel::Message;
use serenity::model::gateway::{GatewayIntents, Ready};
use serenity::model::id::{ChannelId, GuildId};
use serenity::model::voice::VoiceState;
use serenity::prelude::{EventHandler, TypeMapKey};
use songbird::serenity::SerenityInit;
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::config::{BotConfig, BotId};
use crate::db::{Db, PlayLog};
use crate::format::parse_seek_input;
use crate::player::{PlayOutcome, PlayerEngine};
use crate::resolve::normalize_search_query;
use crate::state::PlaybackState;

use crate::voice::JoinError;

/// Instante de boot, para o `[perf]` do `ping`.
pub struct BootInstant(pub Instant);

impl TypeMapKey for BootInstant {
    type Value = Instant;
}

/// Motor partilhado no TypeMap (handler precisa chamar `play`/`skip`/…).
pub struct EngineKey;

impl TypeMapKey for EngineKey {
    type Value = Arc<PlayerEngine>;
}

pub struct DbKey;

impl TypeMapKey for DbKey {
    type Value = Db;
}

pub struct PlaybackStateKey;

impl TypeMapKey for PlaybackStateKey {
    type Value = PlaybackState;
}

pub fn engine_from_ctx(ctx: &Context) -> Option<Arc<PlayerEngine>> {
    ctx.data
        .try_read()
        .ok()
        .and_then(|d| d.get::<EngineKey>().cloned())
}
pub fn db_from_ctx(ctx: &Context) -> Option<Db> {
    ctx.data
        .try_read()
        .ok()
        .and_then(|d| d.get::<DbKey>().cloned())
}

struct Handler {
    bot: BotId,
    prefix: char,
}

impl Handler {
    /// Extrai o corpo do comando se a mensagem começa com o prefixo.
    /// `"!ping x"` com prefixo `!` → `Some("ping x")`; `".ping"` → `None`.
    #[must_use]
    pub fn strip_prefix(prefix: char, content: &str) -> Option<&str> {
        content
            .trim()
            .strip_prefix(prefix)
            .map(str::trim)
            .filter(|b| !b.is_empty())
    }

    /// Normaliza `"!Ping"` → `"ping"` (primeira palavra, minúscula).
    #[must_use]
    pub fn command_name(body: &str) -> &str {
        body.split_whitespace().next().unwrap_or("")
    }

    fn engine(ctx: &Context) -> Option<Arc<PlayerEngine>> {
        engine_from_ctx(ctx)
    }

    fn db(ctx: &Context) -> Option<Db> {
        db_from_ctx(ctx)
    }

    fn log_play(ctx: &Context, log: PlayLog) {
        let Some(db) = Self::db(ctx) else { return };
        tokio::spawn(async move {
            if let Err(e) = db.log_play(log).await {
                warn!("falha ao gravar play_log: {e:#}");
            }
        });
    }

    /// Canal de voz do autor (via cache; `None` = fora de canal de voz).
    fn author_voice(
        ctx: &Context,
        guild_id: GuildId,
        user: serenity::model::id::UserId,
    ) -> Option<ChannelId> {
        ctx.cache
            .guild(guild_id)
            .and_then(|g| g.voice_states.get(&user).and_then(|v| v.channel_id))
    }

    /// Canal onde o bot está (via songbird; `None` = fora de canal).
    async fn bot_voice_channel(ctx: &Context, guild_id: GuildId) -> Option<ChannelId> {
        // Item (e): lê o canal do bot pelo cache de voice states (mesma fonte
        // do /play), sem tomar o lock do Call (try_lock falhava sob start_current).
        let bot_id = ctx.cache.current_user().id;
        ctx.cache
            .guild(guild_id)
            .and_then(|g| g.voice_states.get(&bot_id).and_then(|v| v.channel_id))
    }

    async fn handle_command(&self, ctx: &Context, msg: &Message) -> bool {
        let Some(body) = Self::strip_prefix(self.prefix, &msg.content) else {
            return false;
        };
        let name = Self::command_name(body).to_ascii_lowercase();
        let args = body
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>()
            .join(" ");
        let Some(engine) = Self::engine(ctx) else {
            let _ = msg
                .channel_id
                .say(&ctx.http, "⏳ Ainda inicializando, tente em instantes.")
                .await;
            return true;
        };
        match name.as_str() {
            "ping" => {
                let boot = {
                    let data = ctx.data.read().await;
                    *data.get::<BootInstant>().expect("BootInstant no TypeMap")
                };
                info!(
                    bot = self.bot.name(),
                    user = %msg.author.name,
                    "[perf] comando recebido: ping"
                );
                let text = format!(
                    "🏓 pong ({}, uptime {}s)",
                    self.bot.name(),
                    Instant::now().saturating_duration_since(boot).as_secs()
                );
                if let Err(e) = msg.channel_id.say(&ctx.http, text).await {
                    warn!(bot = self.bot.name(), "falha ao responder ping: {e:?}");
                }
                true
            }
            "play" | "p" | "playnow" | "pn" | "playsc" => {
                let Some(guild_id) = msg.guild_id else {
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, "❌ Use em um servidor.")
                        .await;
                    return true;
                };
                if args.is_empty() {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Diga o que tocar.").await;
                    return true;
                }
                let Some(vc) = Self::author_voice(ctx, guild_id, msg.author.id) else {
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, "❌ Entre num canal de voz primeiro.")
                        .await;
                    return true;
                };
                if let Err(JoinError { user_message }) =
                    crate::voice::check_voice_channel(ctx, self.bot, guild_id, vc).await
                {
                    let _ = msg.channel_id.say(&ctx.http, &user_message).await;
                    return true;
                }
                let query = if name == "playsc" {
                    normalize_search_query(&args, true)
                } else {
                    args.clone()
                };
                let mut searching = msg.channel_id.say(&ctx.http, "🔎 Buscando…").await.ok();
                let front = matches!(name.as_str(), "playnow" | "pn");

                if crate::spotify::is_spotify_url(&query) {
                    match crate::spotify::resolve_spotify(&query, &msg.author.name).await {
                        Ok(sp) => {
                            let mut tracks = sp.tracks;
                            let is_collection = crate::spotify::parse_spotify_ref(&query)
                                .map(|r| {
                                    matches!(
                                        r.kind.as_str(),
                                        "playlist" | "album" | "artist" | "show"
                                    )
                                })
                                .unwrap_or(false);
                            if sp.source == "embed" && is_collection && tracks.len() >= 100 {
                                warn!("Spotify embed limitou ~100 faixas; configure SPOTIFY_CLIENT_ID/SECRET");
                                let text = "⚠️ Sem SPOTIFY_CLIENT_ID/SECRET no .env: carreguei ~100 primeiras faixas do Spotify. Configure para puxar a playlist inteira.".to_string();
                                match searching.take() {
                                    Some(mut m) => {
                                        let _ = m
                                            .edit(&ctx.http, EditMessage::new().content(&text))
                                            .await;
                                    }
                                    None => {
                                        let _ = msg.channel_id.say(&ctx.http, &text).await;
                                    }
                                }
                            }
                            if tracks.len() == 1 && sp.total.unwrap_or(1) == 1 {
                                let t = tracks.remove(0);
                                let q = if !t.query.is_empty() {
                                    t.query
                                } else {
                                    t.title
                                };
                                let res = if front {
                                    engine
                                        .playnext(
                                            guild_id,
                                            vc,
                                            msg.channel_id,
                                            q.clone(),
                                            msg.author.name.clone(),
                                        )
                                        .await
                                } else {
                                    engine
                                        .play(
                                            guild_id,
                                            vc,
                                            msg.channel_id,
                                            q.clone(),
                                            msg.author.name.clone(),
                                        )
                                        .await
                                };
                                match res {
                                    Ok(PlayOutcome::Started) => {
                                        if let Some(m) = searching.take() {
                                            let _ = m.delete(&ctx.http).await;
                                        }
                                    }
                                    Ok(PlayOutcome::Queued { position }) => {
                                        let text = format!("➕ Na fila (posição {position}).");
                                        match searching.take() {
                                            Some(mut m) => {
                                                let _ = m
                                                    .edit(
                                                        &ctx.http,
                                                        EditMessage::new().content(&text),
                                                    )
                                                    .await;
                                            }
                                            None => {
                                                let _ = msg.channel_id.say(&ctx.http, &text).await;
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let text = format!("❌ {e:#}");
                                        match searching.take() {
                                            Some(mut m) => {
                                                let _ = m
                                                    .edit(
                                                        &ctx.http,
                                                        EditMessage::new().content(&text),
                                                    )
                                                    .await;
                                            }
                                            None => {
                                                let _ = msg.channel_id.say(&ctx.http, &text).await;
                                            }
                                        }
                                    }
                                }
                                return true;
                            }
                            let add_res = if front {
                                engine
                                    .enqueue_tracks_next(guild_id, vc, msg.channel_id, tracks)
                                    .await
                            } else {
                                engine
                                    .enqueue_tracks(guild_id, vc, msg.channel_id, tracks)
                                    .await
                            };
                            match add_res {
                                Ok(n) => {
                                    let text = format!(
                                        "✅ **{}**: adicionadas {n} faixas do Spotify.",
                                        sp.title
                                    );
                                    match searching.take() {
                                        Some(mut m) => {
                                            let _ = m
                                                .edit(&ctx.http, EditMessage::new().content(&text))
                                                .await;
                                        }
                                        None => {
                                            let _ = msg.channel_id.say(&ctx.http, &text).await;
                                        }
                                    }
                                }
                                Err(e) => {
                                    let text = format!("❌ {e:#}");
                                    match searching.take() {
                                        Some(mut m) => {
                                            let _ = m
                                                .edit(&ctx.http, EditMessage::new().content(&text))
                                                .await;
                                        }
                                        None => {
                                            let _ = msg.channel_id.say(&ctx.http, &text).await;
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            let text = format!("❌ {e:#}");
                            match searching.take() {
                                Some(mut m) => {
                                    let _ =
                                        m.edit(&ctx.http, EditMessage::new().content(&text)).await;
                                }
                                None => {
                                    let _ = msg.channel_id.say(&ctx.http, &text).await;
                                }
                            }
                        }
                    }
                    return true;
                }

                if crate::format::is_youtube_collection_url(&query) {
                    let limit = crate::format::YOUTUBE_PLAYLIST_FETCH_MAX;
                    match crate::resolve::resolve_playlist(&query, limit, &msg.author.name).await {
                        Ok(pl) => {
                            let capped = pl.tracks.len() >= limit;
                            let add_res = if front {
                                engine
                                    .enqueue_tracks_next(guild_id, vc, msg.channel_id, pl.tracks)
                                    .await
                            } else {
                                engine
                                    .enqueue_tracks(guild_id, vc, msg.channel_id, pl.tracks)
                                    .await
                            };
                            match add_res {
                                Ok(n) => {
                                    let mut text =
                                        format!("✅ **{}**: adicionadas {n} faixas.", pl.title);
                                    if capped {
                                        text.push_str(
                                            " (limite de 100 para playlist/rádio do YouTube)",
                                        );
                                    }
                                    match searching.take() {
                                        Some(mut m) => {
                                            let _ = m
                                                .edit(&ctx.http, EditMessage::new().content(&text))
                                                .await;
                                        }
                                        None => {
                                            let _ = msg.channel_id.say(&ctx.http, &text).await;
                                        }
                                    }
                                }
                                Err(e) => {
                                    let text = format!("❌ {e:#}");
                                    match searching.take() {
                                        Some(mut m) => {
                                            let _ = m
                                                .edit(&ctx.http, EditMessage::new().content(&text))
                                                .await;
                                        }
                                        None => {
                                            let _ = msg.channel_id.say(&ctx.http, &text).await;
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            let text = format!("❌ {e:#}");
                            match searching.take() {
                                Some(mut m) => {
                                    let _ =
                                        m.edit(&ctx.http, EditMessage::new().content(&text)).await;
                                }
                                None => {
                                    let _ = msg.channel_id.say(&ctx.http, &text).await;
                                }
                            }
                        }
                    }
                    return true;
                }

                let res = if front {
                    engine
                        .playnext(
                            guild_id,
                            vc,
                            msg.channel_id,
                            query.clone(),
                            msg.author.name.clone(),
                        )
                        .await
                } else {
                    engine
                        .play(
                            guild_id,
                            vc,
                            msg.channel_id,
                            query.clone(),
                            msg.author.name.clone(),
                        )
                        .await
                };
                match res {
                    Ok(PlayOutcome::Started) => {
                        Self::log_play(
                            ctx,
                            PlayLog {
                                guild_id: guild_id.to_string(),
                                requested_by: Some(msg.author.id.to_string()),
                                query,
                                resolved_title: None,
                                status: "STARTED".into(),
                                error_message: None,
                            },
                        );
                        if let Some(m) = searching {
                            let _ = m.delete(&ctx.http).await;
                        }
                    }
                    Ok(PlayOutcome::Queued { position }) => {
                        let text = format!("➕ Na fila (posição {position}).");
                        match searching {
                            Some(mut m) => {
                                let _ = m.edit(&ctx.http, EditMessage::new().content(&text)).await;
                            }
                            None => {
                                let _ = msg.channel_id.say(&ctx.http, &text).await;
                            }
                        }
                    }
                    Err(e) => {
                        Self::log_play(
                            ctx,
                            PlayLog {
                                guild_id: guild_id.to_string(),
                                requested_by: Some(msg.author.id.to_string()),
                                query,
                                resolved_title: None,
                                status: "FAILED".into(),
                                error_message: Some(format!("{e:#}")),
                            },
                        );
                        let text = format!("❌ {e:#}");
                        match searching {
                            Some(mut m) => {
                                let _ = m.edit(&ctx.http, EditMessage::new().content(&text)).await;
                            }
                            None => {
                                let _ = msg.channel_id.say(&ctx.http, &text).await;
                            }
                        }
                    }
                }
                true
            }
            "skip" | "s" | "next" | "fs" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                // Canal para continuar tocando: o do autor, ou o do bot
                // (skip sem estar no canal ainda avança a fila).
                let vc = match Self::author_voice(ctx, guild_id, msg.author.id) {
                    Some(c) => c,
                    None => match Self::bot_voice_channel(ctx, guild_id).await {
                        Some(c) => c,
                        None => {
                            let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                            return true;
                        }
                    },
                };
                if let Ok(true) = engine.skip(guild_id, vc, msg.channel_id).await {
                    let _ = msg.delete(&ctx.http).await;
                } else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                }
                true
            }
            "stop" | "leave" | "sair" | "dc" | "disconnect" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                match engine.stop(guild_id).await {
                    Ok(_) => {
                        let _ = msg.delete(&ctx.http).await;
                    }
                    Err(e) => {
                        let _ = msg.channel_id.say(&ctx.http, format!("❌ {e:#}")).await;
                    }
                }
                true
            }
            "pause" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let ok = engine.pause(guild_id).await;
                if ok {
                    let _ = msg.delete(&ctx.http).await;
                } else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                }
                true
            }
            "resume" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let ok = engine.resume(guild_id).await;
                if ok {
                    let _ = msg.delete(&ctx.http).await;
                } else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Nada pausado.").await;
                }
                true
            }
            "queue" | "q" | "fila" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let snap = engine.queue_snapshot(guild_id);
                let (embed, rows) = crate::ui::queue_embed(&snap, 0);
                let mut m = CreateMessage::new().embed(embed);
                if !rows.is_empty() {
                    m = m.components(rows);
                }
                let _ = msg.channel_id.send_message(&ctx.http, m).await;
                true
            }
            "np" | "now" | "tocando" | "nowplaying" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let snap = engine.queue_snapshot(guild_id);
                let text = match snap.first() {
                    Some(t) => format!(
                        "🎵 Tocando agora: {}",
                        if t.title.is_empty() {
                            &t.query
                        } else {
                            &t.title
                        }
                    ),
                    None => "📭 Nada tocando.".to_string(),
                };
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            "restart" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let vc = Self::author_voice(ctx, guild_id, msg.author.id)
                    .or(Self::bot_voice_channel(ctx, guild_id).await);
                let Some(vc) = vc else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                    return true;
                };
                let ok = engine
                    .restart(guild_id, vc, msg.channel_id)
                    .await
                    .unwrap_or(false);
                if ok {
                    let _ = msg.delete(&ctx.http).await;
                } else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                }
                true
            }
            "seek" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let Some(secs) = parse_seek_input(&args) else {
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, "❌ Use: `seek 1:30` / `90` / `00:15`.")
                        .await;
                    return true;
                };
                let vc = Self::author_voice(ctx, guild_id, msg.author.id)
                    .or(Self::bot_voice_channel(ctx, guild_id).await);
                let Some(vc) = vc else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                    return true;
                };
                let ok = engine
                    .seek(guild_id, vc, msg.channel_id, secs)
                    .await
                    .unwrap_or(false);
                if ok {
                    let _ = msg.delete(&ctx.http).await;
                } else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                }
                true
            }
            "remove" | "rm" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let pos = args.trim().parse::<usize>().unwrap_or(0);
                let text = match engine.remove(guild_id, pos) {
                    Some(t) => format!(
                        "🗑 Removida: {}",
                        if t.title.is_empty() { t.query } else { t.title }
                    ),
                    None => "❌ Posição inválida. Use `remove 1` para a próxima.".into(),
                };
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            "move" | "mv" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let mut nums = args
                    .split_whitespace()
                    .filter_map(|n| n.parse::<usize>().ok());
                let (from, to) = (nums.next().unwrap_or(0), nums.next().unwrap_or(0));
                let text = match engine.move_queue(guild_id, from, to) {
                    Some(t) => format!("↕ Movida: {t} ({from}→{to})"),
                    None => "❌ Use: `move <de> <para>` (posições da fila, começando em 1).".into(),
                };
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            "shuffle" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let ok = engine.shuffle(guild_id);
                if ok {
                    let _ = msg.delete(&ctx.http).await;
                } else {
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, "❌ Não há o que embaralhar.")
                        .await;
                }
                true
            }
            "loop" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let _ = engine.toggle_loop(guild_id);
                let _ = msg.delete(&ctx.http).await;
                true
            }
            "autoplay" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let _ = engine.toggle_autoplay(guild_id);
                let _ = msg.delete(&ctx.http).await;
                true
            }
            "playlist" | "pl" => {
                let Some(db) = Self::db(ctx) else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ DB indisponível.").await;
                    return true;
                };
                let mut parts = args.split_whitespace();
                let sub = parts.next().unwrap_or("");
                let rest: Vec<&str> = parts.collect();
                let user = msg.author.id.to_string();
                let text = match sub {
                    "criar" => {
                        let nome = rest.join(" ");
                        if nome.is_empty() {
                            "❌ Use: playlist criar <nome>".into()
                        } else {
                            match db.playlist_create(&user, &nome).await {
                                Ok("criado") => format!("✅ Playlist **{nome}** criada."),
                                Ok("existe") => format!("⚠️ Playlist **{nome}** já existe."),
                                _ => "❌ Erro.".into(),
                            }
                        }
                    }
                    "excluir" | "deletar" => {
                        let nome = rest.join(" ");
                        match db.playlist_delete(&user, &nome).await {
                            Ok(true) => format!("🗑 Playlist **{nome}** excluída."),
                            _ => "❌ Playlist não encontrada.".into(),
                        }
                    }
                    "renomear" => {
                        let old = rest.first().copied().unwrap_or("");
                        let new = rest.iter().skip(1).copied().collect::<Vec<_>>().join(" ");
                        if old.is_empty() || new.is_empty() {
                            "❌ Use: playlist renomear <nome> <novo>".into()
                        } else {
                            match db.playlist_rename(&user, old, &new).await {
                                Ok("sucesso") => format!("✅ Renomeada para **{new}**."),
                                Ok("nao_encontrada") => "❌ Playlist não encontrada.".into(),
                                Ok("duplicado") => "❌ Nome já existe.".into(),
                                _ => "❌ Erro.".into(),
                            }
                        }
                    }
                    "add" | "adicionar" => {
                        let nome = rest.first().copied().unwrap_or("");
                        let musica = rest.iter().skip(1).copied().collect::<Vec<_>>().join(" ");
                        if nome.is_empty() || musica.is_empty() {
                            "❌ Use: playlist add <nome> <musica/link>".into()
                        } else if crate::spotify::is_spotify_url(&musica) {
                            match crate::spotify::resolve_spotify(&musica, &msg.author.name).await {
                                Ok(sp) => {
                                    let mut added = 0usize;
                                    let mut dup = 0usize;
                                    for t in sp.tracks {
                                        let row = crate::db::PlaylistTrackRow {
                                            position: 0,
                                            title: t.title.clone(),
                                            url: t.url.clone(),
                                            thumbnail: t.thumbnail.clone(),
                                            uploader: Some(t.uploader.clone()),
                                            duration: t.duration,
                                        };
                                        match db.playlist_add_track(&user, nome, row).await {
                                            Ok("adicionado") => added += 1,
                                            Ok("ja_existe") => dup += 1,
                                            Ok("playlist_nao_encontrada") => {
                                                return {
                                                    let _ = msg
                                                        .channel_id
                                                        .say(
                                                            &ctx.http,
                                                            "❌ Playlist não encontrada.",
                                                        )
                                                        .await;
                                                    true
                                                };
                                            }
                                            _ => {}
                                        }
                                    }
                                    let mut out = format!("✅ {added} faixa(s) do Spotify adicionada(s) em **{nome}**.");
                                    if dup > 0 {
                                        out.push_str(&format!(" ({dup} já existia)"));
                                    }
                                    let is_collection = crate::spotify::parse_spotify_ref(&musica)
                                        .map(|r| {
                                            matches!(
                                                r.kind.as_str(),
                                                "playlist" | "album" | "artist" | "show"
                                            )
                                        })
                                        .unwrap_or(false);
                                    if sp.source == "embed" && is_collection && added + dup >= 100 {
                                        out.push_str("\n⚠️ Sem SPOTIFY_CLIENT_ID/SECRET: só ~100 primeiras faixas.");
                                    }
                                    out
                                }
                                Err(e) => format!("❌ {e:#}"),
                            }
                        } else {
                            match crate::resolve::resolve_track(&musica, &msg.author.name).await {
                                Ok(r) => {
                                    let t = r.track;
                                    let row = crate::db::PlaylistTrackRow {
                                        position: 0,
                                        title: t.title.clone(),
                                        url: t.url,
                                        thumbnail: t.thumbnail,
                                        uploader: Some(t.uploader),
                                        duration: t.duration,
                                    };
                                    match db.playlist_add_track(&user, nome, row).await {
                                        Ok("adicionado") => {
                                            format!("✅ **{}** adicionada em **{nome}**.", t.title)
                                        }
                                        Ok("ja_existe") => "⚠️ Faixa já existe na playlist.".into(),
                                        Ok("playlist_nao_encontrada") => {
                                            "❌ Playlist não encontrada.".into()
                                        }
                                        _ => "❌ Erro.".into(),
                                    }
                                }
                                Err(e) => format!("❌ {e:#}"),
                            }
                        }
                    }
                    "remover" | "remove" => {
                        let nome = rest.first().copied().unwrap_or("");
                        let pos = rest.get(1).and_then(|p| p.parse::<i64>().ok()).unwrap_or(0);
                        match db.playlist_remove_track(&user, nome, pos).await {
                            Ok(Some(t)) if t == "__POSICAO_INVALIDA__" => {
                                "❌ Posição inválida.".into()
                            }
                            Ok(Some(t)) => format!("🗑 Removida: {t}"),
                            Ok(None) => "❌ Playlist não encontrada.".into(),
                            Err(e) => format!("❌ {e:#}"),
                        }
                    }
                    "mover" | "move" => {
                        let nome = rest.first().copied().unwrap_or("");
                        let de = rest.get(1).and_then(|p| p.parse::<i64>().ok()).unwrap_or(0);
                        let para = rest.get(2).and_then(|p| p.parse::<i64>().ok()).unwrap_or(0);
                        match db.playlist_move_track(&user, nome, de, para).await {
                            Ok("sucesso") => format!("↕ Movida ({de}→{para}) em **{nome}**."),
                            Ok("playlist_nao_encontrada") => "❌ Playlist não encontrada.".into(),
                            Ok(_) => "❌ Posições inválidas.".into(),
                            Err(e) => format!("❌ {e:#}"),
                        }
                    }
                    "listar" | "list" => {
                        let nome = rest.join(" ");
                        match db.playlist_get_tracks(&user, &nome).await {
                            Ok(None) => {
                                let _ = msg
                                    .channel_id
                                    .say(&ctx.http, "❌ Playlist não encontrada.")
                                    .await;
                                return true;
                            }
                            Ok(Some(rows)) => {
                                let (embed, rows_c) =
                                    crate::ui::playlist_tracks_embed(&nome, &rows, 0);
                                let mut m = CreateMessage::new().embed(embed);
                                if !rows_c.is_empty() {
                                    m = m.components(rows_c);
                                }
                                if let Ok(sent) = msg.channel_id.send_message(&ctx.http, m).await {
                                    crate::ui::remember_plist_view(sent.id, user.clone(), nome);
                                }
                                return true;
                            }
                            Err(e) => {
                                let _ = msg.channel_id.say(&ctx.http, format!("❌ {e:#}")).await;
                                return true;
                            }
                        }
                    }
                    "tocar" | "play" => {
                        let nome = rest.join(" ");
                        let Some(guild_id) = msg.guild_id else {
                            return true;
                        };
                        let Some(vc) = Self::author_voice(ctx, guild_id, msg.author.id) else {
                            let _ = msg
                                .channel_id
                                .say(&ctx.http, "❌ Entre num canal de voz primeiro.")
                                .await;
                            return true;
                        };
                        match db.playlist_get_tracks(&user, &nome).await {
                            Ok(Some(rows)) if !rows.is_empty() => {
                                let tracks: Vec<_> = rows
                                    .into_iter()
                                    .map(|r| {
                                        let mut t = crate::state::Track {
                                            title: r.title,
                                            url: r.url.clone(),
                                            thumbnail: r.thumbnail,
                                            uploader: r
                                                .uploader
                                                .unwrap_or_else(|| "Desconhecido".into()),
                                            duration: r.duration,
                                            is_opus: None,
                                            requested_by: msg.author.name.clone(),
                                            query: r.url,
                                        };
                                        if t.query.is_empty() {
                                            t.query = t.title.clone();
                                        }
                                        t
                                    })
                                    .collect();
                                match engine
                                    .enqueue_tracks(guild_id, vc, msg.channel_id, tracks)
                                    .await
                                {
                                    Ok(_) => {
                                        let _ = msg.delete(&ctx.http).await;
                                        return true;
                                    }
                                    Err(e) => format!("❌ {e:#}"),
                                }
                            }
                            Ok(Some(_)) => "❌ Playlist vazia.".into(),
                            Ok(None) => "❌ Playlist não encontrada.".into(),
                            Err(e) => format!("❌ {e:#}"),
                        }
                    }
                    _ => {
                        "Uso: playlist criar|excluir|renomear|add|remover|mover|listar|tocar".into()
                    }
                };
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            "playlists" => {
                let Some(db) = Self::db(ctx) else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ DB indisponível.").await;
                    return true;
                };
                let sub = args.split_whitespace().next().unwrap_or("minhas");
                let text = match sub {
                    "servidor" | "server" => match db.playlists_list_server().await {
                        Ok(rows) if rows.is_empty() => "📭 Nenhuma playlist no servidor.".into(),
                        Ok(rows) => {
                            let mut out = String::from("📜 Playlists do servidor:\n");
                            for (uid, pls) in rows {
                                out.push_str(&format!("<@{uid}>:\n"));
                                for p in pls {
                                    out.push_str(&format!("  - {} ({})\n", p.name, p.total_tracks));
                                }
                            }
                            out
                        }
                        Err(e) => format!("❌ {e:#}"),
                    },
                    _ => match db.playlists_list(&msg.author.id.to_string()).await {
                        Ok(rows) if rows.is_empty() => "📭 Você não tem playlists.".into(),
                        Ok(rows) => {
                            let mut out = String::from("📜 Suas playlists:\n");
                            for p in rows {
                                out.push_str(&format!(
                                    "- **{}** ({} faixas)\n",
                                    p.name, p.total_tracks
                                ));
                            }
                            out
                        }
                        Err(e) => format!("❌ {e:#}"),
                    },
                };
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            "history" | "historico" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let Some(db) = Self::db(ctx) else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ DB indisponível.").await;
                    return true;
                };
                let page = args.trim().parse::<usize>().unwrap_or(1).saturating_sub(1);
                match db.history(&guild_id.to_string(), 200).await {
                    Ok(rows) if rows.is_empty() => {
                        let _ = msg.channel_id.say(&ctx.http, "📭 Sem histórico.").await;
                    }
                    Ok(rows) => {
                        let (embed, rows_c) = crate::ui::history_embed(&rows, page);
                        let mut m = CreateMessage::new().embed(embed);
                        if !rows_c.is_empty() {
                            m = m.components(rows_c);
                        }
                        let _ = msg.channel_id.send_message(&ctx.http, m).await;
                    }
                    Err(e) => {
                        let _ = msg.channel_id.say(&ctx.http, format!("❌ {e:#}")).await;
                    }
                }
                true
            }
            "bass" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let dbv = args.trim().replace(',', ".").parse::<f32>().unwrap_or(6.0);
                let _ = engine.set_bass(guild_id, dbv).await;
                engine.update_panel_for_guild(guild_id).await;
                let _ = msg.delete(&ctx.http).await;
                true
            }
            "nightcore" | "nc" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let vc = Self::author_voice(ctx, guild_id, msg.author.id)
                    .or(Self::bot_voice_channel(ctx, guild_id).await);
                let Some(vc) = vc else {
                    let _ = msg.channel_id.say(&ctx.http, "❌ Nada tocando.").await;
                    return true;
                };
                let rate = args.trim().replace(',', ".").parse::<f32>().unwrap_or(1.25);
                match engine
                    .set_nightcore(guild_id, vc, msg.channel_id, rate)
                    .await
                {
                    Ok(_) => {
                        engine.update_panel_for_guild(guild_id).await;
                        let _ = msg.delete(&ctx.http).await;
                    }
                    Err(e) => {
                        let _ = msg.channel_id.say(&ctx.http, format!("❌ {e:#}")).await;
                    }
                }
                true
            }
            "goto" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let page = args.trim().parse::<usize>().unwrap_or(1).saturating_sub(1);
                let snap = engine.queue_snapshot(guild_id);
                let (embed, rows) = crate::ui::queue_embed(&snap, page);
                let mut m = CreateMessage::new().embed(embed);
                if !rows.is_empty() {
                    m = m.components(rows);
                }
                let _ = msg.channel_id.send_message(&ctx.http, m).await;
                true
            }
            "clear" | "clearqueue" => {
                let Some(guild_id) = msg.guild_id else {
                    return true;
                };
                let n = engine.clear_queue(guild_id);
                let text = if n == 0 {
                    "📭 A fila já está vazia.".to_string()
                } else {
                    format!("🧹 Fila limpa ({n} faixa(s) removida(s)).")
                };
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            "back" | "previous" | "prev" => {
                let _ = msg
                    .channel_id
                    .say(
                        &ctx.http,
                        "⚠️ `back` ainda não está disponível nesta versão.",
                    )
                    .await;
                true
            }
            "volume" | "vol" => {
                let _ = msg.channel_id.say(&ctx.http, "⚠️ Use `bass <dB>` para ajuste de graves (volume global ainda não disponível).").await;
                true
            }
            "help" | "ajuda" => {
                let p = self.prefix;
                let text = format!(
                    "Comandos: {p}play {p}playsc {p}playnow {p}skip {p}stop {p}pause {p}resume {p}seek {p}restart {p}queue {p}np {p}remove {p}move {p}shuffle {p}clear {p}loop {p}autoplay {p}bass {p}nightcore {p}goto {p}playlist {p}playlists {p}history {p}help {p}ping\nAliases: {p}p {p}pn {p}s {p}fs {p}dc {p}q {p}fila {p}np {p}pl"
                );
                let _ = msg.channel_id.say(&ctx.http, text).await;
                true
            }
            _ => false,
        }
    }

    /// Sai do canal e limpa a fila quando todos os humanos saírem.
    async fn maybe_autoleave(ctx: &Context, old: &Option<VoiceState>, new: &VoiceState) {
        let Some(guild_id) = new.guild_id else { return };
        // Canal do bot (songbird registrado no TypeMap pelo register_songbird).
        let songbird = songbird::get(ctx).await;
        let bot_channel: Option<ChannelId> = songbird.as_ref().and_then(|sb| {
            sb.get(guild_id).and_then(|call| {
                call.try_lock()
                    .ok()
                    .and_then(|c| c.current_channel().map(|sc| ChannelId::new(sc.0.get())))
            })
        });
        let Some(bot_vc) = bot_channel else { return };
        // Alguém SAIU do canal do bot?
        let left_bot_channel = old.as_ref().and_then(|o| o.channel_id) == Some(bot_vc)
            && new.channel_id != Some(bot_vc);
        if !left_bot_channel {
            return;
        }
        // Ainda há humanos no canal?
        let humans_left = ctx
            .cache
            .guild(guild_id)
            .map(|g| {
                g.voice_states
                    .values()
                    .filter(|v| v.channel_id == Some(bot_vc))
                    .filter_map(|v| g.members.get(&v.user_id))
                    .any(|m| !m.user.bot)
            })
            .unwrap_or(true);
        if humans_left {
            return;
        }
        info!("[perf] canal vazio — saindo e limpando fila");
        if let Some(engine) = Self::engine(ctx) {
            let _ = engine.stop(guild_id).await;
        }
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        info!(bot = self.bot.name(), user = %ready.user.name, "online");
        // O songbird registrado via `register_songbird()` é inicializado pelo
        // gateway neste ponto (`initialise_client_data` já rodou) — o engine
        // usa ESSA instância, nunca uma `Songbird::serenity()` órfã.
        if let Some(songbird) = songbird::get(&ctx).await {
            let playback = {
                let data = ctx.data.read().await;
                data.get::<PlaybackStateKey>()
                    .cloned()
                    .expect("PlaybackState no TypeMap")
            };
            let engine = PlayerEngine::new(self.bot, songbird, ctx.http.clone(), playback);
            let mut data = ctx.data.write().await;
            data.insert::<EngineKey>(engine);
        } else {
            warn!(
                bot = self.bot.name(),
                "songbird ausente no ready — play indisponível"
            );
        }
    }

    async fn message(&self, ctx: Context, msg: Message) {
        if msg.author.bot {
            return;
        }
        self.handle_command(&ctx, &msg).await;
    }

    async fn voice_state_update(&self, ctx: Context, old: Option<VoiceState>, new: VoiceState) {
        Self::maybe_autoleave(&ctx, &old, &new).await;
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Component(comp) => self.handle_component(&ctx, comp).await,
            Interaction::Command(cmd) => {
                if let Err(e) = crate::slash::handle(&ctx, &cmd).await {
                    tracing::warn!("slash erro: {e:#}");
                    let _ = cmd
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content(format!("❌ {e:#}"))
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                }
            }
            _ => {}
        }
    }
}

impl Handler {
    async fn handle_component(
        &self,
        ctx: &Context,
        comp: serenity::model::application::ComponentInteraction,
    ) {
        let Some(guild_id) = comp.guild_id else {
            return;
        };
        let custom_id = comp.data.custom_id.clone();
        // Trava: mesmo canal de voz do bot (ou sem bot tocando = ok para fila).
        let bot_vc = Self::bot_voice_channel(ctx, guild_id).await;
        let author_vc = Self::author_voice(ctx, guild_id, comp.user.id);
        if bot_vc.is_some() && author_vc != bot_vc {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(
                                "❌ Entre no mesmo canal de voz que eu para usar os controles.",
                            )
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        let Some(engine) = Self::engine(ctx) else {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⏳ Ainda inicializando, tente em instantes.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        };
        match custom_id.as_str() {
            "btn_skip" => {
                // Item (a): nunca ignorar em silêncio — se vc None, warn + efêmero.
                let Some(vc) = author_vc.or(bot_vc) else {
                    warn!(
                        bot = self.bot.name(),
                        guild = guild_id.get(),
                        "btn_skip: sem canal de voz (author_vc/bot_vc None)"
                    );
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("❌ Não estou em canal de voz.")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                };
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                    .await;
                // Item (b): erro do skip vira warn + mensagem (não `let _ =`).
                if let Err(e) = engine.skip(guild_id, vc, comp.channel_id).await {
                    warn!(
                        bot = self.bot.name(),
                        guild = guild_id.get(),
                        "btn_skip falhou: {e:#}"
                    );
                    let _ = comp.channel_id.say(&ctx.http, format!("❌ {e:#}")).await;
                }
            }
            "btn_stop" => {
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                    .await;
                let _ = engine.stop(guild_id).await;
            }
            "btn_restart" => {
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                    .await;
                let vc = author_vc.or(bot_vc);
                if let Some(vc) = vc {
                    let _ = engine.restart(guild_id, vc, comp.channel_id).await;
                }
            }
            "btn_pauseresume" => {
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                    .await;
                if !engine.queue_snapshot(guild_id).is_empty() {
                    let was_paused = engine.is_paused(guild_id).await;
                    if was_paused {
                        let _ = engine.resume(guild_id).await;
                    } else {
                        let _ = engine.pause(guild_id).await;
                    }
                }
            }
            "btn_shuffle" => {
                let ok = engine.shuffle(guild_id);
                let msg = if ok {
                    "🔀 Fila embaralhada."
                } else {
                    "❌ Poucas músicas para embaralhar."
                };
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(msg)
                                .ephemeral(true),
                        ),
                    )
                    .await;
                engine.update_panel_for_guild(guild_id).await;
            }
            "btn_autoplay" => {
                let on = engine.toggle_autoplay(guild_id);
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(if on {
                                    "📻 Autoplay ligado."
                                } else {
                                    "📻 Autoplay desligado."
                                })
                                .ephemeral(true),
                        ),
                    )
                    .await;
                engine.update_panel_for_guild(guild_id).await;
            }

            "btn_queue" => {
                let snap = engine.queue_snapshot(guild_id);
                let (embed, rows) = crate::ui::queue_embed(&snap, 0);
                let mut msg = CreateInteractionResponseMessage::new()
                    .embed(embed)
                    .ephemeral(true);
                if !rows.is_empty() {
                    msg = msg.components(rows);
                }
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Message(msg))
                    .await;
            }
            id if id.starts_with("queue_prev_") || id.starts_with("queue_next_") => {
                let parts: Vec<&str> = id.split('_').collect();
                let page: usize = parts.get(2).and_then(|p| p.parse().ok()).unwrap_or(0);
                let page = if id.starts_with("queue_next_") {
                    page.saturating_add(1)
                } else {
                    page.saturating_sub(1)
                };
                let snap = engine.queue_snapshot(guild_id);
                let (embed, rows) = crate::ui::queue_embed(&snap, page);
                let mut msg = CreateInteractionResponseMessage::new().embed(embed);
                if !rows.is_empty() {
                    msg = msg.components(rows);
                }
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::UpdateMessage(msg))
                    .await;
            }
            id if id.starts_with("queue_goto_") => {
                let parts: Vec<&str> = id.split('_').collect();
                let total: usize = parts
                    .get(4)
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(1)
                    .max(1);
                let modal = serenity::utils::CreateQuickModal::new("Ir para página").field(
                    serenity::builder::CreateInputText::new(
                        serenity::model::application::InputTextStyle::Short,
                        format!("Página (1-{total})"),
                        "page",
                    )
                    .placeholder("1")
                    .required(true),
                );
                if let Ok(Some(resp)) = comp.quick_modal(ctx, modal).await {
                    let page = resp
                        .inputs
                        .first()
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .unwrap_or(1);
                    let page = page.saturating_sub(1).min(total.saturating_sub(1));
                    let snap = engine.queue_snapshot(guild_id);
                    let (embed, rows) = crate::ui::queue_embed(&snap, page);
                    let mut msg = CreateInteractionResponseMessage::new().embed(embed);
                    if !rows.is_empty() {
                        msg = msg.components(rows);
                    }
                    let _ = resp
                        .interaction
                        .create_response(&ctx.http, CreateInteractionResponse::UpdateMessage(msg))
                        .await;
                }
            }
            id if id.starts_with("plist_prev_") || id.starts_with("plist_next_") => {
                let Some(db) = Self::db(ctx) else {
                    let _ = comp
                        .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                        .await;
                    return;
                };
                let parts: Vec<&str> = id.split('_').collect();
                let page: usize = parts.get(2).and_then(|p| p.parse().ok()).unwrap_or(0);
                let page = if id.starts_with("plist_next_") {
                    page.saturating_add(1)
                } else {
                    page.saturating_sub(1)
                };
                if let Some((uid, name)) = crate::ui::get_plist_view(comp.message.id) {
                    if let Ok(Some(rows)) = db.playlist_get_tracks(&uid, &name).await {
                        let (embed, rows_c) = crate::ui::playlist_tracks_embed(&name, &rows, page);
                        let mut msg = CreateInteractionResponseMessage::new().embed(embed);
                        if !rows_c.is_empty() {
                            msg = msg.components(rows_c);
                        }
                        let _ = comp
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::UpdateMessage(msg),
                            )
                            .await;
                        return;
                    }
                }
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                    .await;
            }
            id if id.starts_with("plist_goto_") => {
                let parts: Vec<&str> = id.split('_').collect();
                let total: usize = parts
                    .get(4)
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(1)
                    .max(1);
                let Some(db) = Self::db(ctx) else {
                    return;
                };
                let modal = serenity::utils::CreateQuickModal::new("Ir para página").field(
                    serenity::builder::CreateInputText::new(
                        serenity::model::application::InputTextStyle::Short,
                        format!("Página (1-{total})"),
                        "page",
                    )
                    .placeholder("1")
                    .required(true),
                );
                if let Ok(Some(resp)) = comp.quick_modal(ctx, modal).await {
                    let page = resp
                        .inputs
                        .first()
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .unwrap_or(1);
                    let page = page.saturating_sub(1).min(total.saturating_sub(1));
                    if let Some((uid, name)) = crate::ui::get_plist_view(comp.message.id) {
                        if let Ok(Some(rows)) = db.playlist_get_tracks(&uid, &name).await {
                            let (embed, rows_c) =
                                crate::ui::playlist_tracks_embed(&name, &rows, page);
                            let mut msg = CreateInteractionResponseMessage::new().embed(embed);
                            if !rows_c.is_empty() {
                                msg = msg.components(rows_c);
                            }
                            let _ = resp
                                .interaction
                                .create_response(
                                    &ctx.http,
                                    CreateInteractionResponse::UpdateMessage(msg),
                                )
                                .await;
                        }
                    }
                }
            }
            id if id.starts_with("hist_prev_") || id.starts_with("hist_next_") => {
                let Some(db) = Self::db(ctx) else {
                    let _ = comp
                        .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                        .await;
                    return;
                };
                let parts: Vec<&str> = id.split('_').collect();
                let page: usize = parts.get(2).and_then(|p| p.parse().ok()).unwrap_or(0);
                let page = if id.starts_with("hist_next_") {
                    page.saturating_add(1)
                } else {
                    page.saturating_sub(1)
                };
                let gid = guild_id.to_string();
                if let Ok(rows) = db.history(&gid, 200).await {
                    let (embed, rows_c) = crate::ui::history_embed(&rows, page);
                    let mut msg = CreateInteractionResponseMessage::new().embed(embed);
                    if !rows_c.is_empty() {
                        msg = msg.components(rows_c);
                    }
                    let _ = comp
                        .create_response(&ctx.http, CreateInteractionResponse::UpdateMessage(msg))
                        .await;
                } else {
                    let _ = comp
                        .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                        .await;
                }
            }
            id if id.starts_with("hist_goto_") => {
                let parts: Vec<&str> = id.split('_').collect();
                let total: usize = parts
                    .get(4)
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(1)
                    .max(1);
                let Some(db) = Self::db(ctx) else {
                    return;
                };
                let modal = serenity::utils::CreateQuickModal::new("Ir para página").field(
                    serenity::builder::CreateInputText::new(
                        serenity::model::application::InputTextStyle::Short,
                        format!("Página (1-{total})"),
                        "page",
                    )
                    .placeholder("1")
                    .required(true),
                );
                if let Ok(Some(resp)) = comp.quick_modal(ctx, modal).await {
                    let page = resp
                        .inputs
                        .first()
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .unwrap_or(1);
                    let page = page.saturating_sub(1).min(total.saturating_sub(1));
                    let gid = guild_id.to_string();
                    if let Ok(rows) = db.history(&gid, 200).await {
                        let (embed, rows_c) = crate::ui::history_embed(&rows, page);
                        let mut msg = CreateInteractionResponseMessage::new().embed(embed);
                        if !rows_c.is_empty() {
                            msg = msg.components(rows_c);
                        }
                        let _ = resp
                            .interaction
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::UpdateMessage(msg),
                            )
                            .await;
                    }
                }
            }
            _ => {
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                    .await;
            }
        }
    }
}

/// Sobe UM cliente Discord para a instância dada. Instala shutdown limpo
/// (`SIGINT`/`SIGTERM` → sai do canal + `ShuttingDown`) e roda até parar.
///
/// # Errors
/// Retorna erro se o cliente não puder ser criado ou cair na conexão inicial.
pub async fn run_client(cfg: BotConfig, state: PlaybackState, db: Db) -> Result<()> {
    let started_at = Instant::now();
    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT
        | GatewayIntents::GUILD_VOICE_STATES;
    let handler = Handler {
        bot: cfg.bot,
        prefix: cfg.prefix,
    };
    let client = serenity::Client::builder(&cfg.token, intents)
        .event_handler(handler)
        .register_songbird()
        .type_map_insert::<BootInstant>(started_at)
        .type_map_insert::<PlaybackStateKey>(state)
        .type_map_insert::<DbKey>(db)
        .await?;
    info!(bot = cfg.bot.name(), prefix = %cfg.prefix, "conectando…");

    // Shutdown limpo: SIGINT/SIGTERM → para o cliente (o Drop do motor mata
    // os filhos via ChildGuard; o leave é feito pelo `stop` do autosair ou
    // pelo encerramento do processo).
    let mut client = client;
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let mut shutdown_tx = Some(shutdown_tx);
    let shard_manager = client.shard_manager.clone();
    tokio::spawn(async move {
        let sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
        let sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
        let (sig, mut sigint, mut sigterm) = match (sigint, sigterm) {
            (Ok(i), Ok(t)) => ("", i, t),
            _ => return,
        };
        tokio::select! {
            _ = sigint.recv() => { let _ = sig; info!("SIGINT — encerrando"); }
            _ = sigterm.recv() => { info!("SIGTERM — encerrando"); }
        }
        shard_manager.shutdown_all().await;
        if let Some(tx) = shutdown_tx.take() {
            let _ = tx.send(());
        }
    });
    tokio::select! {
        res = client.start() => {
            if let Err(e) = res {
                warn!("cliente caiu: {e:#}");
            }
        }
        _ = shutdown_rx => {
            info!("shutdown limpo concluído");
        }
    }
    Ok(())
}

/// Qual instância rodar neste processo: `MYST_ID=myst1|myst2` (padrão myst1).
#[must_use]
pub fn bot_id_from_env() -> BotId {
    match std::env::var("MYST_ID").as_deref() {
        Ok("myst2") => BotId::Myst2,
        _ => BotId::Myst1,
    }
}

/// Par (bot, prefixo) esperado — usado no teste de fumaça sem rede.
#[must_use]
pub const fn expected_prefix(bot: BotId) -> char {
    match bot {
        BotId::Myst1 => '!',
        BotId::Myst2 => '.',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Item 9a: `engine_from_ctx` não deve panic se o EngineKey não existir
    /// (comando antes do ready). Retorna None em vez de `expect`.
    #[tokio::test]
    async fn engine_returns_none_before_ready() {
        // TypeMap vazio (sem EngineKey) → engine_from_ctx deve ser None.
        let data: std::sync::Arc<tokio::sync::RwLock<serenity::prelude::TypeMap>> =
            Default::default();
        let got = data
            .try_read()
            .ok()
            .and_then(|d| d.get::<EngineKey>().cloned());
        assert!(got.is_none(), "engine deve ser None sem EngineKey");
    }

    #[test]
    fn prefix_routing_myst1_bang_myst2_dot() {
        // myst1 escuta `!`, myst2 escuta `.`; ambos normalizam p/ mesmo nome.
        assert_eq!(Handler::strip_prefix('!', "!ping"), Some("ping"));
        assert_eq!(Handler::strip_prefix('.', ".ping"), Some("ping"));
        assert_eq!(Handler::strip_prefix('!', ".ping"), None);
        assert_eq!(Handler::strip_prefix('.', "!ping"), None);
        assert_eq!(Handler::strip_prefix('!', "!"), None);
        assert_eq!(Handler::strip_prefix('!', "  !queue  "), Some("queue"));
        assert_eq!(Handler::command_name("Ping arg"), "Ping");
        assert_eq!(
            Handler::command_name("playnext x").to_ascii_lowercase(),
            "playnext"
        );
    }

    #[test]
    fn parses_command_args() {
        let body = "seek 1:30 extra";
        assert_eq!(Handler::command_name(body), "seek");
        let args = body
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(args, "1:30 extra");
        assert_eq!(parse_seek_input("1:30"), Some(90));
    }

    #[test]
    fn expected_prefixes_match_bot() {
        assert_eq!(expected_prefix(BotId::Myst1), '!');
        assert_eq!(expected_prefix(BotId::Myst2), '.');
    }
}
