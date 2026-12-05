//! Slash commands: definição, deploy e dispatch.
//!
//! Para adicionar um comando novo: (1) crie-o em `definitions()`, (2) trate em
//! `handle()`. O deploy registra em todos os GUILDS do `.env` (atualiza na hora)
//! e limpa os comandos globais para não duplicar.

use anyhow::{Context, Result};
use tracing::warn;

use serenity::builder::{
    CreateCommand, CreateCommandOption, CreateInteractionResponse,
    CreateInteractionResponseMessage, EditInteractionResponse,
};
use serenity::http::Http;
use serenity::model::application::{CommandDataOptionValue, CommandInteraction, CommandOptionType};
use serenity::model::id::GuildId;

use crate::config::BotConfig;
use crate::discord::{db_from_ctx, EngineKey};
use crate::format::parse_seek_input;
use crate::player::PlayOutcome;
use crate::resolve::normalize_search_query;
use crate::ui;

pub fn definitions() -> Vec<CreateCommand> {
    vec![
        cmd("play", "Adiciona música à fila").add_option(str_opt("musica", "Nome ou link", true)),
        cmd("playsc", "Adiciona música do SoundCloud à fila").add_option(str_opt(
            "musica",
            "Nome ou link",
            true,
        )),
        cmd("playnow", "Fura a fila: toca a seguir").add_option(str_opt(
            "musica",
            "Nome ou link",
            true,
        )),
        cmd("stop", "Para, limpa a fila e sai do canal"),
        cmd("skip", "Pula a música atual"),
        cmd("restart", "Reinicia a música atual"),
        cmd("pause", "Pausa a reprodução"),
        cmd("resume", "Retoma a reprodução"),
        cmd("queue", "Mostra a fila"),
        cmd("np", "Mostra a música atual"),
        cmd("clear", "Limpa a fila (mantém a música atual)"),
        cmd("seek", "Pula para um tempo (ex: 1:30, 90)").add_option(str_opt(
            "tempo",
            "MM:SS, H:MM:SS ou segundos",
            true,
        )),
        cmd("remove", "Remove música da fila").add_option(int_opt(
            "posicao",
            "Posição na fila (1 = próxima)",
            true,
            1,
        )),
        cmd("move", "Move música na fila")
            .add_option(int_opt("de", "Posição atual", true, 1))
            .add_option(int_opt("para", "Nova posição", true, 1)),
        cmd("shuffle", "Embaralha a fila"),
        cmd("loop", "Liga/desliga loop da faixa atual"),
        cmd("autoplay", "Liga/desliga autoplay"),
        cmd("bass", "Ajusta bass boost (dB, 0 desliga)").add_option(str_opt(
            "valor",
            "dB (ex: 6, 0 desliga)",
            false,
        )),
        cmd("nightcore", "Ajusta nightcore (velocidade, 1 normal)").add_option(str_opt(
            "valor",
            "Velocidade (ex: 1.25, 1 desliga)",
            false,
        )),
        cmd("goto", "Pula para página da fila").add_option(int_opt("pagina", "Página", true, 1)),
        cmd("history", "Histórico de músicas deste servidor")
            .add_option(int_opt("pagina", "Página", false, 1)),
        cmd("playlist", "Gerencia playlists")
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "criar", "Cria playlist")
                    .add_sub_option(str_opt("nome", "Nome", true)),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "excluir",
                    "Exclui playlist",
                )
                .add_sub_option(str_opt("nome", "Nome", true)),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "renomear",
                    "Renomeia playlist",
                )
                .add_sub_option(str_opt("nome", "Nome atual", true))
                .add_sub_option(str_opt("novo", "Novo nome", true)),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "add",
                    "Adiciona faixa na playlist",
                )
                .add_sub_option(str_opt("nome", "Nome da playlist", true))
                .add_sub_option(str_opt("musica", "Nome ou link", true)),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "remover",
                    "Remove faixa da playlist",
                )
                .add_sub_option(str_opt("nome", "Nome da playlist", true))
                .add_sub_option(int_opt("posicao", "Posição", true, 1)),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "mover",
                    "Move faixa na playlist",
                )
                .add_sub_option(str_opt("nome", "Nome da playlist", true))
                .add_sub_option(int_opt("de", "De", true, 1))
                .add_sub_option(int_opt("para", "Para", true, 1)),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "listar",
                    "Lista faixas da playlist",
                )
                .add_sub_option(str_opt("nome", "Nome da playlist", true)),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "tocar",
                    "Toca uma playlist",
                )
                .add_sub_option(str_opt("nome", "Nome da playlist", true)),
            ),
        cmd("playlists", "Lista playlists")
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "minhas",
                "Minhas playlists",
            ))
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "servidor",
                "Playlists do servidor",
            )),
        cmd("ping", "Pong + uptime"),
        cmd("help", "Lista comandos"),
    ]
}

fn cmd(name: &str, desc: &str) -> CreateCommand {
    CreateCommand::new(name).description(desc)
}
fn str_opt(name: &str, desc: &str, required: bool) -> CreateCommandOption {
    CreateCommandOption::new(CommandOptionType::String, name, desc).required(required)
}
fn int_opt(name: &str, desc: &str, required: bool, min: u64) -> CreateCommandOption {
    CreateCommandOption::new(CommandOptionType::Integer, name, desc)
        .required(required)
        .min_int_value(min)
}

fn subcommand(
    cmd: &CommandInteraction,
) -> Option<(&str, &Vec<serenity::model::application::CommandDataOption>)> {
    for o in &cmd.data.options {
        if let CommandDataOptionValue::SubCommand(opts) = &o.value {
            return Some((o.name.as_str(), opts));
        }
    }
    None
}
fn sub_opt_string(
    opts: &[serenity::model::application::CommandDataOption],
    name: &str,
) -> Option<String> {
    for o in opts {
        if o.name == name {
            if let CommandDataOptionValue::String(s) = &o.value {
                return Some(s.clone());
            }
        }
    }
    None
}
fn sub_opt_i64(
    opts: &[serenity::model::application::CommandDataOption],
    name: &str,
) -> Option<i64> {
    for o in opts {
        if o.name == name {
            if let CommandDataOptionValue::Integer(i) = &o.value {
                return Some(*i);
            }
        }
    }
    None
}

fn opt_string(cmd: &CommandInteraction, name: &str) -> Option<String> {
    for o in &cmd.data.options {
        if o.name == name {
            if let CommandDataOptionValue::String(s) = &o.value {
                return Some(s.clone());
            }
        }
    }
    None
}
fn opt_i64(cmd: &CommandInteraction, name: &str) -> Option<i64> {
    for o in &cmd.data.options {
        if o.name == name {
            if let CommandDataOptionValue::Integer(i) = &o.value {
                return Some(*i);
            }
        }
    }
    None
}

fn opt_f64(cmd: &CommandInteraction, name: &str) -> Option<f64> {
    cmd.data
        .options
        .iter()
        .find(|o| o.name == name)
        .and_then(|o| match &o.value {
            CommandDataOptionValue::Number(v) => Some(*v),
            CommandDataOptionValue::Integer(v) => Some(*v as f64),
            CommandDataOptionValue::String(s) => s.replace(',', ".").parse().ok(),
            _ => None,
        })
}

pub async fn deploy(http: &Http, cfg: &BotConfig) -> Result<()> {
    let cmds = definitions();
    anyhow::ensure!(
        !cfg.guilds.is_empty(),
        "GUILDS vazio no .env — nada para registrar"
    );
    for gid in &cfg.guilds {
        let guild = GuildId::new(*gid);
        http.create_guild_commands(guild, &cmds)
            .await
            .context("registrar comandos de guild")?;
        tracing::info!("registrados {} comandos em guild {gid}", cmds.len());
    }
    // Limpa globais para evitar duplicação global+guild.
    http.create_global_commands(&Vec::<CreateCommand>::new())
        .await
        .context("limpar comandos globais")?;
    tracing::info!(
        "deploy slash concluído ({} comandos, {} guilds)",
        cmds.len(),
        cfg.guilds.len()
    );
    Ok(())
}

pub async fn handle(ctx: &serenity::client::Context, cmd: &CommandInteraction) -> Result<()> {
    let Some(guild_id) = cmd.guild_id else {
        respond_ephemeral(ctx, cmd, "❌ Use em um servidor.").await?;
        return Ok(());
    };
    let name = cmd.data.name.as_str();
    let engine = {
        let data = ctx.data.read().await;
        data.get::<EngineKey>().cloned().context("engine ausente")?
    };
    let db = db_from_ctx(ctx);

    match name {
        "ping" => {
            respond_ephemeral(ctx, cmd, "🏓 pong").await?;
        }
        "help" => {
            respond_ephemeral(ctx, cmd, "Comandos: /play /playsc /playnow /skip /stop /pause /resume /seek /restart /queue /np /remove /move /shuffle /clear /loop /autoplay /bass /nightcore /goto /playlist /playlists /history /ping").await?;
        }
        "play" | "playsc" | "playnow" => {
            let query = opt_string(cmd, "musica").unwrap_or_default();
            if query.is_empty() {
                respond_ephemeral(ctx, cmd, "❌ Diga o que tocar.").await?;
                return Ok(());
            }
            let Some(vc) = author_voice(ctx, guild_id, cmd.user.id) else {
                respond_ephemeral(ctx, cmd, "❌ Entre num canal de voz primeiro.").await?;
                return Ok(());
            };
            let bot = engine.bot_id();
            if let Err(e) = crate::voice::check_voice_channel(ctx, bot, guild_id, vc).await {
                respond_ephemeral(ctx, cmd, &e.user_message).await?;
                return Ok(());
            }
            cmd.create_response(
                &ctx.http,
                CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
            )
            .await?;
            let q = if name == "playsc" {
                normalize_search_query(&query, true)
            } else {
                query.clone()
            };
            let front = name == "playnow";

            if crate::spotify::is_spotify_url(&q) {
                match crate::spotify::resolve_spotify(&q, &cmd.user.name).await {
                    Ok(sp) => {
                        let mut tracks = sp.tracks;
                        let is_collection = crate::spotify::parse_spotify_ref(&q)
                            .map(|r| {
                                matches!(r.kind.as_str(), "playlist" | "album" | "artist" | "show")
                            })
                            .unwrap_or(false);
                        let warn_100 = sp.source == "embed" && is_collection && tracks.len() >= 100;
                        if warn_100 {
                            warn!("Spotify embed limitou ~100 faixas; configure SPOTIFY_CLIENT_ID/SECRET");
                        }
                        if tracks.len() == 1 && sp.total.unwrap_or(1) == 1 {
                            let t = tracks.remove(0);
                            let qq = if !t.query.is_empty() {
                                t.query
                            } else {
                                t.title
                            };
                            let res = if front {
                                engine
                                    .playnext(
                                        guild_id,
                                        vc,
                                        cmd.channel_id,
                                        qq,
                                        cmd.user.name.clone(),
                                    )
                                    .await
                            } else {
                                engine
                                    .play(guild_id, vc, cmd.channel_id, qq, cmd.user.name.clone())
                                    .await
                            };
                            match res {
                                Ok(PlayOutcome::Started) => {
                                    cmd.edit_response(
                                        &ctx.http,
                                        EditInteractionResponse::new().content("✅"),
                                    )
                                    .await?;
                                    let _ = cmd.delete_response(&ctx.http).await;
                                }
                                Ok(PlayOutcome::Queued { position }) => {
                                    cmd.edit_response(
                                        &ctx.http,
                                        EditInteractionResponse::new()
                                            .content(format!("➕ Na fila (posição {position}).")),
                                    )
                                    .await?;
                                }
                                Err(e) => {
                                    cmd.edit_response(
                                        &ctx.http,
                                        EditInteractionResponse::new().content(format!("❌ {e:#}")),
                                    )
                                    .await?;
                                }
                            }
                            return Ok(());
                        }
                        let add_res = if front {
                            engine
                                .enqueue_tracks_next(guild_id, vc, cmd.channel_id, tracks)
                                .await
                        } else {
                            engine
                                .enqueue_tracks(guild_id, vc, cmd.channel_id, tracks)
                                .await
                        };
                        match add_res {
                            Ok(n) => {
                                let mut text = format!(
                                    "✅ **{}**: adicionadas {n} faixas do Spotify.",
                                    sp.title
                                );
                                if warn_100 {
                                    text.push_str("\n⚠️ Sem SPOTIFY_CLIENT_ID/SECRET: só ~100 primeiras faixas. Configure para puxar a playlist inteira.");
                                }
                                cmd.edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(text),
                                )
                                .await?;
                            }
                            Err(e) => {
                                cmd.edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(format!("❌ {e:#}")),
                                )
                                .await?;
                            }
                        }
                    }
                    Err(e) => {
                        cmd.edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!("❌ {e:#}")),
                        )
                        .await?;
                    }
                }
                return Ok(());
            }

            if crate::format::is_youtube_collection_url(&q) {
                let limit = crate::format::YOUTUBE_PLAYLIST_FETCH_MAX;
                match crate::resolve::resolve_playlist(&q, limit, &cmd.user.name).await {
                    Ok(pl) => {
                        let capped = pl.tracks.len() >= limit;
                        let add_res = if front {
                            engine
                                .enqueue_tracks_next(guild_id, vc, cmd.channel_id, pl.tracks)
                                .await
                        } else {
                            engine
                                .enqueue_tracks(guild_id, vc, cmd.channel_id, pl.tracks)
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
                                cmd.edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(text),
                                )
                                .await?;
                            }
                            Err(e) => {
                                cmd.edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(format!("❌ {e:#}")),
                                )
                                .await?;
                            }
                        }
                    }
                    Err(e) => {
                        cmd.edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!("❌ {e:#}")),
                        )
                        .await?;
                    }
                }
                return Ok(());
            }

            let res = if front {
                engine
                    .playnext(
                        guild_id,
                        vc,
                        cmd.channel_id,
                        q.clone(),
                        cmd.user.name.clone(),
                    )
                    .await
            } else {
                engine
                    .play(
                        guild_id,
                        vc,
                        cmd.channel_id,
                        q.clone(),
                        cmd.user.name.clone(),
                    )
                    .await
            };
            match res {
                Ok(PlayOutcome::Started) => {
                    cmd.edit_response(&ctx.http, EditInteractionResponse::new().content("✅"))
                        .await?;
                    let _ = cmd.delete_response(&ctx.http).await;
                }
                Ok(PlayOutcome::Queued { position }) => {
                    cmd.edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content(format!("➕ Na fila (posição {position}).")),
                    )
                    .await?;
                }
                Err(e) => {
                    cmd.edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content(format!("❌ {e:#}")),
                    )
                    .await?;
                }
            }
        }
        "stop" => {
            engine.stop(guild_id).await.ok();
            respond_ephemeral(ctx, cmd, "✅").await?;
        }
        "skip" => {
            let vc =
                author_voice(ctx, guild_id, cmd.user.id).or(bot_voice_channel(ctx, guild_id).await);
            let Some(vc) = vc else {
                respond_ephemeral(ctx, cmd, "❌ Nada tocando.").await?;
                return Ok(());
            };
            let ok = engine
                .skip(guild_id, vc, cmd.channel_id)
                .await
                .unwrap_or(false);
            if ok {
                respond_ephemeral(ctx, cmd, "✅").await?;
            } else {
                respond_ephemeral(ctx, cmd, "❌ Nada tocando.").await?;
            }
        }
        "restart" => {
            let vc =
                author_voice(ctx, guild_id, cmd.user.id).or(bot_voice_channel(ctx, guild_id).await);
            let Some(vc) = vc else {
                respond_ephemeral(ctx, cmd, "❌ Nada tocando.").await?;
                return Ok(());
            };
            let ok = engine
                .restart(guild_id, vc, cmd.channel_id)
                .await
                .unwrap_or(false);
            if ok {
                respond_ephemeral(ctx, cmd, "✅").await?;
            } else {
                respond_ephemeral(ctx, cmd, "❌ Nada tocando.").await?;
            }
        }
        "pause" => {
            let ok = engine.pause(guild_id).await;
            if ok {
                respond_ephemeral(ctx, cmd, "✅").await?;
            } else {
                respond_ephemeral(ctx, cmd, "❌ Nada tocando.").await?;
            }
        }
        "resume" => {
            let ok = engine.resume(guild_id).await;
            if ok {
                respond_ephemeral(ctx, cmd, "✅").await?;
            } else {
                respond_ephemeral(ctx, cmd, "❌ Nada pausado.").await?;
            }
        }
        "queue" => {
            let snap = engine.queue_snapshot(guild_id);
            let (embed, rows) = ui::queue_embed(&snap, 0);
            let mut msg = CreateInteractionResponseMessage::new()
                .embed(embed)
                .ephemeral(true);
            if !rows.is_empty() {
                msg = msg.components(rows);
            }
            cmd.create_response(&ctx.http, CreateInteractionResponse::Message(msg))
                .await?;
        }
        "np" => {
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
            respond(ctx, cmd, &text).await?;
        }
        "seek" => {
            let raw = opt_string(cmd, "tempo").unwrap_or_default();
            let Some(secs) = parse_seek_input(&raw) else {
                respond_ephemeral(ctx, cmd, "❌ Use: `1:30` / `90` / `00:15`.").await?;
                return Ok(());
            };
            let vc =
                author_voice(ctx, guild_id, cmd.user.id).or(bot_voice_channel(ctx, guild_id).await);
            let Some(vc) = vc else {
                respond_ephemeral(ctx, cmd, "❌ Nada tocando.").await?;
                return Ok(());
            };
            cmd.create_response(
                &ctx.http,
                CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
            )
            .await?;
            let ok = engine
                .seek(guild_id, vc, cmd.channel_id, secs)
                .await
                .unwrap_or(false);
            if ok {
                cmd.edit_response(&ctx.http, EditInteractionResponse::new().content("✅"))
                    .await?;
                let _ = cmd.delete_response(&ctx.http).await;
            } else {
                cmd.edit_response(
                    &ctx.http,
                    EditInteractionResponse::new().content("❌ Nada tocando."),
                )
                .await?;
            }
        }
        "remove" => {
            let pos = opt_i64(cmd, "posicao").unwrap_or(0) as usize;
            let text = match engine.remove(guild_id, pos) {
                Some(t) => format!(
                    "🗑 Removida: {}",
                    if t.title.is_empty() { t.query } else { t.title }
                ),
                None => "❌ Posição inválida. Use 1 para a próxima.".into(),
            };
            respond(ctx, cmd, &text).await?;
        }
        "move" => {
            let from = opt_i64(cmd, "de").unwrap_or(0) as usize;
            let to = opt_i64(cmd, "para").unwrap_or(0) as usize;
            let text = match engine.move_queue(guild_id, from, to) {
                Some(t) => format!("↕ Movida: {t} ({from}→{to})"),
                None => "❌ Posições inválidas.".into(),
            };
            respond(ctx, cmd, &text).await?;
        }
        "shuffle" => {
            let ok = engine.shuffle(guild_id);
            if ok {
                respond_ephemeral(ctx, cmd, "✅").await?;
            } else {
                respond_ephemeral(ctx, cmd, "❌ Não há o que embaralhar.").await?;
            }
        }
        "clear" => {
            let n = engine.clear_queue(guild_id);
            let text = if n == 0 {
                "📭 A fila já está vazia.".to_string()
            } else {
                format!("🧹 Fila limpa ({n} faixa(s) removida(s)).")
            };
            respond_ephemeral(ctx, cmd, &text).await?;
        }
        "loop" => {
            let _ = engine.toggle_loop(guild_id);
            respond_ephemeral(ctx, cmd, "✅").await?;
        }
        "autoplay" => {
            let on = engine.toggle_autoplay(guild_id);
            respond_ephemeral(
                ctx,
                cmd,
                if on {
                    "📻 Autoplay ligado."
                } else {
                    "📻 Autoplay desligado."
                },
            )
            .await?;
        }
        "bass" => {
            let val = opt_f64(cmd, "valor").unwrap_or(6.0) as f32;
            let db = engine.set_bass(guild_id, val).await;
            engine.update_panel_for_guild(guild_id).await;
            let embed = ui::status_embed("🎚️ Bass", &format!("{db:.1} dB"));
            cmd.create_response(
                &ctx.http,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .embed(embed)
                        .ephemeral(true),
                ),
            )
            .await?;
        }
        "nightcore" => {
            let vc =
                author_voice(ctx, guild_id, cmd.user.id).or(bot_voice_channel(ctx, guild_id).await);
            let Some(vc) = vc else {
                respond_ephemeral(ctx, cmd, "❌ Nada tocando.").await?;
                return Ok(());
            };
            let val = opt_f64(cmd, "valor").unwrap_or(1.25) as f32;
            match engine
                .set_nightcore(guild_id, vc, cmd.channel_id, val)
                .await
            {
                Ok(r) => {
                    engine.update_panel_for_guild(guild_id).await;
                    let embed = ui::status_embed("⚡ Nightcore", &format!("{r:.2}x"));
                    cmd.create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .embed(embed)
                                .ephemeral(true),
                        ),
                    )
                    .await?;
                }
                Err(e) => respond_ephemeral(ctx, cmd, &format!("❌ {e:#}")).await?,
            }
        }
        "goto" => {
            let page = (opt_i64(cmd, "pagina").unwrap_or(1).max(1) as usize).saturating_sub(1);
            let snap = engine.queue_snapshot(guild_id);
            let (embed, rows) = ui::queue_embed(&snap, page);
            let mut msg = CreateInteractionResponseMessage::new()
                .embed(embed)
                .ephemeral(true);
            if !rows.is_empty() {
                msg = msg.components(rows);
            }
            cmd.create_response(&ctx.http, CreateInteractionResponse::Message(msg))
                .await?;
        }
        "playlist" => {
            let Some(db) = db.clone() else {
                respond_ephemeral(ctx, cmd, "❌ DB indisponível.").await?;
                return Ok(());
            };
            let Some((sub, opts)) = subcommand(cmd) else {
                respond_ephemeral(ctx, cmd, "❌ Subcomando inválido.").await?;
                return Ok(());
            };
            let user = cmd.user.id.to_string();
            match sub {
                "criar" => {
                    let nome = sub_opt_string(opts, "nome").unwrap_or_default();
                    let msg = match db.playlist_create(&user, &nome).await? {
                        "criado" => format!("✅ Playlist **{nome}** criada."),
                        "existe" => format!("⚠️ Playlist **{nome}** já existe."),
                        _ => "❌ Erro.".into(),
                    };
                    respond_ephemeral(ctx, cmd, &msg).await?;
                }
                "excluir" => {
                    let nome = sub_opt_string(opts, "nome").unwrap_or_default();
                    let ok = db.playlist_delete(&user, &nome).await?;
                    let msg = if ok {
                        format!("🗑 Playlist **{nome}** excluída.")
                    } else {
                        "❌ Playlist não encontrada.".into()
                    };
                    respond_ephemeral(ctx, cmd, &msg).await?;
                }
                "renomear" => {
                    let nome = sub_opt_string(opts, "nome").unwrap_or_default();
                    let novo = sub_opt_string(opts, "novo").unwrap_or_default();
                    let msg = match db.playlist_rename(&user, &nome, &novo).await? {
                        "sucesso" => format!("✅ Renomeada para **{novo}**."),
                        "nao_encontrada" => "❌ Playlist não encontrada.".into(),
                        "duplicado" => "❌ Já existe playlist com esse nome.".into(),
                        _ => "❌ Erro.".into(),
                    };
                    respond_ephemeral(ctx, cmd, &msg).await?;
                }
                "add" => {
                    let nome = sub_opt_string(opts, "nome").unwrap_or_default();
                    let musica = sub_opt_string(opts, "musica").unwrap_or_default();
                    cmd.create_response(
                        &ctx.http,
                        CreateInteractionResponse::Defer(
                            CreateInteractionResponseMessage::new().ephemeral(true),
                        ),
                    )
                    .await?;
                    if crate::spotify::is_spotify_url(&musica) {
                        match crate::spotify::resolve_spotify(&musica, &cmd.user.name).await {
                            Ok(sp) => {
                                let mut added = 0usize;
                                let mut dup = 0usize;
                                let mut missing = false;
                                let is_collection = crate::spotify::parse_spotify_ref(&musica)
                                    .map(|r| {
                                        matches!(
                                            r.kind.as_str(),
                                            "playlist" | "album" | "artist" | "show"
                                        )
                                    })
                                    .unwrap_or(false);
                                for t in sp.tracks {
                                    let row = crate::db::PlaylistTrackRow {
                                        position: 0,
                                        title: t.title.clone(),
                                        url: t.url.clone(),
                                        thumbnail: t.thumbnail.clone(),
                                        uploader: Some(t.uploader.clone()),
                                        duration: t.duration,
                                    };
                                    match db.playlist_add_track(&user, &nome, row).await? {
                                        "adicionado" => added += 1,
                                        "ja_existe" => dup += 1,
                                        "playlist_nao_encontrada" => {
                                            missing = true;
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                                let mut msg = if missing {
                                    "❌ Playlist não encontrada.".to_string()
                                } else {
                                    format!("✅ {added} faixa(s) do Spotify adicionada(s) em **{nome}**.")
                                };
                                if !missing && dup > 0 {
                                    msg.push_str(&format!(" ({dup} já existia)"));
                                }
                                if !missing
                                    && sp.source == "embed"
                                    && is_collection
                                    && added + dup >= 100
                                {
                                    msg.push_str("\n⚠️ Sem SPOTIFY_CLIENT_ID/SECRET: só ~100 primeiras faixas.");
                                }
                                cmd.edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(msg),
                                )
                                .await?;
                            }
                            Err(e) => {
                                cmd.edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(format!("❌ {e:#}")),
                                )
                                .await?;
                            }
                        }
                    } else {
                        match crate::resolve::resolve_track(&musica, &cmd.user.name).await {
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
                                let st = db.playlist_add_track(&user, &nome, row).await?;
                                let msg = match st {
                                    "adicionado" => {
                                        format!("✅ **{}** adicionada em **{nome}**.", t.title)
                                    }
                                    "ja_existe" => "⚠️ Essa faixa já está na playlist.".into(),
                                    "playlist_nao_encontrada" => {
                                        "❌ Playlist não encontrada.".into()
                                    }
                                    _ => "❌ Erro.".into(),
                                };
                                cmd.edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(msg),
                                )
                                .await?;
                            }
                            Err(e) => {
                                cmd.edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(format!("❌ {e:#}")),
                                )
                                .await?;
                            }
                        }
                    }
                }
                "remover" => {
                    let nome = sub_opt_string(opts, "nome").unwrap_or_default();
                    let pos = sub_opt_i64(opts, "posicao").unwrap_or(0);
                    match db.playlist_remove_track(&user, &nome, pos).await? {
                        Some(t) if t == "__POSICAO_INVALIDA__" => {
                            respond_ephemeral(ctx, cmd, "❌ Posição inválida.").await?
                        }
                        Some(t) => respond_ephemeral(ctx, cmd, &format!("🗑 Removida: {t}")).await?,
                        None => respond_ephemeral(ctx, cmd, "❌ Playlist não encontrada.").await?,
                    }
                }
                "mover" => {
                    let nome = sub_opt_string(opts, "nome").unwrap_or_default();
                    let de = sub_opt_i64(opts, "de").unwrap_or(0);
                    let para = sub_opt_i64(opts, "para").unwrap_or(0);
                    let msg = match db.playlist_move_track(&user, &nome, de, para).await? {
                        "sucesso" => format!("↕ Movida ({de}→{para}) em **{nome}**."),
                        "playlist_nao_encontrada" => "❌ Playlist não encontrada.".into(),
                        "fora_dos_limites" | "mesma_posicao" => "❌ Posições inválidas.".into(),
                        _ => "❌ Erro.".into(),
                    };
                    respond_ephemeral(ctx, cmd, &msg).await?;
                }
                "listar" => {
                    let nome = sub_opt_string(opts, "nome").unwrap_or_default();
                    match db.playlist_get_tracks(&user, &nome).await? {
                        None => respond_ephemeral(ctx, cmd, "❌ Playlist não encontrada.").await?,
                        Some(rows) => {
                            let (embed, rows_c) = crate::ui::playlist_tracks_embed(&nome, &rows, 0);
                            let mut msg = CreateInteractionResponseMessage::new()
                                .embed(embed)
                                .ephemeral(true);
                            if !rows_c.is_empty() {
                                msg = msg.components(rows_c);
                            }
                            cmd.create_response(&ctx.http, CreateInteractionResponse::Message(msg))
                                .await?;
                            if let Ok(sent) = cmd.get_response(&ctx.http).await {
                                crate::ui::remember_plist_view(sent.id, user.clone(), nome);
                            }
                        }
                    }
                }
                "tocar" => {
                    let nome = sub_opt_string(opts, "nome").unwrap_or_default();
                    let Some(vc) = author_voice(ctx, guild_id, cmd.user.id) else {
                        respond_ephemeral(ctx, cmd, "❌ Entre num canal de voz primeiro.").await?;
                        return Ok(());
                    };
                    let bot = engine.bot_id();
                    if let Err(e) = crate::voice::check_voice_channel(ctx, bot, guild_id, vc).await
                    {
                        respond_ephemeral(ctx, cmd, &e.user_message).await?;
                        return Ok(());
                    }
                    let Some(rows) = db.playlist_get_tracks(&user, &nome).await? else {
                        respond_ephemeral(ctx, cmd, "❌ Playlist não encontrada.").await?;
                        return Ok(());
                    };
                    if rows.is_empty() {
                        respond_ephemeral(ctx, cmd, "❌ Playlist vazia.").await?;
                        return Ok(());
                    }
                    cmd.create_response(
                        &ctx.http,
                        CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
                    )
                    .await?;
                    let tracks: Vec<_> = rows
                        .into_iter()
                        .map(|r| crate::state::Track {
                            title: r.title,
                            url: r.url,
                            thumbnail: r.thumbnail,
                            uploader: r.uploader.unwrap_or_else(|| "Desconhecido".into()),
                            duration: r.duration,
                            is_opus: None,
                            requested_by: cmd.user.name.clone(),
                            query: String::new(),
                        })
                        .map(|mut t| {
                            if t.query.is_empty() {
                                t.query = t.url.clone();
                            }
                            t
                        })
                        .collect();
                    let _added = engine
                        .enqueue_tracks(guild_id, vc, cmd.channel_id, tracks)
                        .await?;
                    cmd.edit_response(&ctx.http, EditInteractionResponse::new().content("✅"))
                        .await?;
                    let _ = cmd.delete_response(&ctx.http).await;
                }
                _ => respond_ephemeral(ctx, cmd, "❌ Subcomando inválido.").await?,
            }
        }
        "playlists" => {
            let Some(db) = db.clone() else {
                respond_ephemeral(ctx, cmd, "❌ DB indisponível.").await?;
                return Ok(());
            };
            let Some((sub, _)) = subcommand(cmd) else {
                respond_ephemeral(ctx, cmd, "❌ Use /playlists minhas ou /playlists servidor")
                    .await?;
                return Ok(());
            };
            match sub {
                "minhas" => {
                    let rows = db.playlists_list(&cmd.user.id.to_string()).await?;
                    if rows.is_empty() {
                        respond_ephemeral(ctx, cmd, "📭 Você não tem playlists.").await?;
                    } else {
                        let mut out = String::from("📜 Suas playlists:\n");
                        for r in rows {
                            out.push_str(&format!(
                                "- **{}** ({} faixas)\n",
                                r.name, r.total_tracks
                            ));
                        }
                        respond_ephemeral(ctx, cmd, &out).await?;
                    }
                }
                "servidor" => {
                    let rows = db.playlists_list_server().await?;
                    if rows.is_empty() {
                        respond_ephemeral(ctx, cmd, "📭 Nenhuma playlist no servidor.").await?;
                    } else {
                        let mut out = String::from("📜 Playlists do servidor:\n");
                        for (uid, pls) in rows.iter().take(20) {
                            out.push_str(&format!("<@{uid}>:\n"));
                            for p in pls {
                                out.push_str(&format!(
                                    "  - {} ({} faixas)\n",
                                    p.name, p.total_tracks
                                ));
                            }
                        }
                        respond_ephemeral(ctx, cmd, &out).await?;
                    }
                }
                _ => respond_ephemeral(ctx, cmd, "❌ Subcomando inválido.").await?,
            }
        }
        "history" => {
            let Some(db) = db else {
                respond_ephemeral(ctx, cmd, "❌ DB indisponível.").await?;
                return Ok(());
            };
            let page = opt_i64(cmd, "pagina").unwrap_or(1).max(1) as usize - 1;
            match db.history(&guild_id.to_string(), 200).await {
                Ok(rows) if rows.is_empty() => {
                    respond_ephemeral(ctx, cmd, "📭 Sem histórico.").await?;
                }
                Ok(rows) => {
                    let (embed, rows_c) = ui::history_embed(&rows, page);
                    let mut msg = CreateInteractionResponseMessage::new()
                        .embed(embed)
                        .ephemeral(true);
                    if !rows_c.is_empty() {
                        msg = msg.components(rows_c);
                    }
                    cmd.create_response(&ctx.http, CreateInteractionResponse::Message(msg))
                        .await?;
                }
                Err(e) => {
                    respond_ephemeral(ctx, cmd, &format!("❌ {e:#}")).await?;
                }
            }
        }
        _ => {
            respond_ephemeral(ctx, cmd, &format!("❌ Comando `/{name}` sem handler.")).await?;
        }
    }
    Ok(())
}

async fn respond(
    ctx: &serenity::client::Context,
    cmd: &CommandInteraction,
    text: &str,
) -> Result<()> {
    cmd.create_response(
        &ctx.http,
        CreateInteractionResponse::Message(CreateInteractionResponseMessage::new().content(text)),
    )
    .await?;
    Ok(())
}
async fn respond_ephemeral(
    ctx: &serenity::client::Context,
    cmd: &CommandInteraction,
    text: &str,
) -> Result<()> {
    cmd.create_response(
        &ctx.http,
        CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .content(text)
                .ephemeral(true),
        ),
    )
    .await?;
    Ok(())
}

fn author_voice(
    ctx: &serenity::client::Context,
    guild_id: GuildId,
    user: serenity::model::id::UserId,
) -> Option<serenity::model::id::ChannelId> {
    ctx.cache
        .guild(guild_id)
        .and_then(|g| g.voice_states.get(&user).and_then(|v| v.channel_id))
}

async fn bot_voice_channel(
    ctx: &serenity::client::Context,
    guild_id: GuildId,
) -> Option<serenity::model::id::ChannelId> {
    // Item (e): cache de voice states (mesma fonte do /play), sem lock do Call.
    let bot_id = ctx.cache.current_user().id;
    ctx.cache
        .guild(guild_id)
        .and_then(|g| g.voice_states.get(&bot_id).and_then(|v| v.channel_id))
}
