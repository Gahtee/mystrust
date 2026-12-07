//! Embeds e componentes do painel musical (porte leve do `paineis.js`).

use serenity::builder::{
    CreateActionRow, CreateButton, CreateEmbed, CreateEmbedFooter, CreateMessage, EditMessage,
};
use serenity::model::Colour;

use crate::format::{format_time, progress_bar};
use crate::state::Track;
use serenity::model::id::MessageId;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

pub fn plist_views() -> &'static Mutex<HashMap<u64, (String, String)>> {
    static V: OnceLock<Mutex<HashMap<u64, (String, String)>>> = OnceLock::new();
    V.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn remember_plist_view(msg: MessageId, user_id: String, name: String) {
    let mut m = plist_views().lock().expect("plist_views mutex");
    if m.len() > 500 {
        m.clear();
    }
    m.insert(msg.get(), (user_id, name));
}

pub fn get_plist_view(msg: MessageId) -> Option<(String, String)> {
    plist_views()
        .lock()
        .expect("plist_views mutex")
        .get(&msg.get())
        .cloned()
}

pub struct PanelFlags {
    pub autoplay: bool,
    pub loop_enabled: bool,
    pub bass_db: f32,
    pub nightcore: f32,
}

pub fn now_playing_embed(track: &Track, elapsed_secs: f64, flags: &PanelFlags) -> CreateEmbed {
    let title = if track.title.is_empty() {
        "🔍 Buscando dados da faixa..."
    } else {
        &track.title
    };
    let dur = track.duration.filter(|d| d.is_finite() && *d > 0.0);
    let elapsed = dur
        .map(|d| elapsed_secs.clamp(0.0, d))
        .unwrap_or(elapsed_secs.max(0.0));
    let barra = match dur {
        Some(d) => format!(
            "{}\n`{} / {}`",
            progress_bar(elapsed, d, 20),
            format_time(Some(elapsed)),
            format_time(Some(d))
        ),
        None => "🔍 *Carregando informações...*".to_string(),
    };
    let pedido_por = if track.requested_by.is_empty() {
        "📻 Autoplay".to_string()
    } else if track.requested_by.chars().all(|c| c.is_ascii_digit()) {
        format!("<@{}>", track.requested_by)
    } else {
        track.requested_by.clone()
    };
    let mut extras: Vec<String> = Vec::new();
    if flags.autoplay {
        extras.push("📻 Autoplay ON".to_string());
    }
    if flags.loop_enabled {
        extras.push("🔂 Loop ON".to_string());
    }
    if flags.bass_db > 0.0 {
        extras.push(format!("🎚️ Bass {:.1}dB", flags.bass_db));
    }
    if (flags.nightcore - 1.0).abs() > f32::EPSILON {
        extras.push(format!("⚡ Nightcore {:.2}x", flags.nightcore));
    }
    let footer = if extras.is_empty() {
        "MystMusic • Controle pelos botões abaixo".to_string()
    } else {
        format!("MystMusic • {}", extras.join(" • "))
    };
    let desc = if track.url.starts_with("http") {
        format!("**[{title}]({})**\n{barra}", track.url)
    } else {
        format!("**{title}**\n{barra}")
    };
    let mut e = CreateEmbed::new()
        .colour(Colour::new(0x5865F2))
        .title("🎶 Tocando Agora")
        .description(desc)
        .field("📺 Canal", truncate(&track.uploader, 256), true)
        .field("👤 Pedido por", pedido_por, true)
        .footer(CreateEmbedFooter::new(footer));
    if let Some(thumb) = track.thumbnail.as_deref().filter(|t| !t.is_empty()) {
        e = e.thumbnail(thumb);
    }
    e
}

pub fn controls_row1() -> CreateActionRow {
    CreateActionRow::Buttons(vec![
        CreateButton::new("btn_restart")
            .label("🔄")
            .style(serenity::all::ButtonStyle::Primary),
        CreateButton::new("btn_stop")
            .label("⏹️")
            .style(serenity::all::ButtonStyle::Danger),
        CreateButton::new("btn_skip")
            .label("⏭️")
            .style(serenity::all::ButtonStyle::Primary),
        CreateButton::new("btn_shuffle")
            .label("🔀")
            .style(serenity::all::ButtonStyle::Primary),
    ])
}

pub fn controls_row2(paused: bool) -> CreateActionRow {
    let pause_label = if paused {
        "▶️ Retomar"
    } else {
        "⏸️ Pausar"
    };
    CreateActionRow::Buttons(vec![
        CreateButton::new("btn_pauseresume")
            .label(pause_label)
            .style(serenity::all::ButtonStyle::Secondary),
        CreateButton::new("btn_autoplay")
            .label("📻")
            .style(serenity::all::ButtonStyle::Secondary),
        CreateButton::new("btn_queue")
            .label("📋 Fila")
            .style(serenity::all::ButtonStyle::Secondary),
    ])
}

pub fn now_playing_message(
    track: &Track,
    elapsed_secs: f64,
    flags: &PanelFlags,
    paused: bool,
) -> CreateMessage {
    CreateMessage::new()
        .embed(now_playing_embed(track, elapsed_secs, flags))
        .components(vec![controls_row1(), controls_row2(paused)])
}

pub fn now_playing_edit(
    track: &Track,
    elapsed_secs: f64,
    flags: &PanelFlags,
    paused: bool,
) -> EditMessage {
    EditMessage::new()
        .embed(now_playing_embed(track, elapsed_secs, flags))
        .components(vec![controls_row1(), controls_row2(paused)])
}

pub struct TrackLine {
    pub title: String,
    pub url: String,
    pub requested_by: Option<String>,
}

fn track_label(title: &str, url: &str) -> String {
    let name = truncate(if title.is_empty() { url } else { title }, 80);
    if url.starts_with("http") {
        format!("[{name}]({url})")
    } else {
        name
    }
}

fn requested_label(requested_by: Option<&str>) -> String {
    match requested_by.filter(|s| !s.is_empty()) {
        Some(u) if u.chars().all(|c| c.is_ascii_digit()) => format!("<@{u}>"),
        Some(u) => u.to_string(),
        None => "📻 Autoplay".to_string(),
    }
}

pub fn paged_tracks_embed(
    id: &str,
    title: &str,
    now: Option<&TrackLine>,
    tracks: &[TrackLine],
    page: usize,
    empty_text: &str,
    total_label: &str,
) -> (CreateEmbed, Vec<CreateActionRow>) {
    let per_page = 10usize;
    let total_pages = ((tracks.len().saturating_sub(1)) / per_page + 1).max(1);
    let page = page.min(total_pages.saturating_sub(1));
    let mut e = CreateEmbed::new()
        .colour(Colour::new(0x5865F2))
        .title(title);

    if now.is_none() && tracks.is_empty() {
        e = e.description(empty_text);
        return (e, vec![]);
    }

    let mut desc = String::new();
    if let Some(now) = now {
        desc.push_str(&format!(
            "**Tocando Agora:**\n🔹 {} | {}\n\n",
            track_label(&now.title, &now.url),
            requested_label(now.requested_by.as_deref())
        ));
    }
    if tracks.is_empty() {
        if now.is_some() {
            desc.push_str("_Não há mais músicas na fila._");
            e = e.footer(CreateEmbedFooter::new("Nenhuma música na fila"));
        }
    } else {
        if now.is_some() {
            desc.push_str("**Próximas Músicas:**\n");
        }
        let start = page * per_page;
        let end = (start + per_page).min(tracks.len());
        for (i, t) in tracks.iter().enumerate().take(end).skip(start) {
            let n = i + 1;
            let line = match t.requested_by.as_deref() {
                Some(_) => format!(
                    "`{n}.` {} | {}\n",
                    track_label(&t.title, &t.url),
                    requested_label(t.requested_by.as_deref())
                ),
                None => format!("`{n}.` {}\n", track_label(&t.title, &t.url)),
            };
            desc.push_str(&line);
        }
        let total = tracks.len();
        let footer = if total_label == "fila" {
            format!(
                "Página {} de {} • Total de {} músicas na fila",
                page + 1,
                total_pages,
                total
            )
        } else {
            format!("Página {} de {} • {} músicas", page + 1, total_pages, total)
        };
        e = e.footer(CreateEmbedFooter::new(footer));
    }
    e = e.description(truncate(&desc, 4000));
    if tracks.len() <= per_page {
        return (e, vec![]);
    }
    let row = CreateActionRow::Buttons(vec![
        CreateButton::new(format!("{id}_prev_{page}"))
            .label("◀️")
            .style(serenity::all::ButtonStyle::Secondary)
            .disabled(page == 0),
        CreateButton::new(format!("{id}_goto_{page}_{total_pages}"))
            .label("🔢 Ir para...")
            .style(serenity::all::ButtonStyle::Primary),
        CreateButton::new(format!("{id}_next_{page}"))
            .label("▶️")
            .style(serenity::all::ButtonStyle::Secondary)
            .disabled(page + 1 >= total_pages),
    ]);
    (e, vec![row])
}

pub fn queue_embed(queue: &[Track], page: usize) -> (CreateEmbed, Vec<CreateActionRow>) {
    if queue.is_empty() {
        return paged_tracks_embed(
            "queue",
            "📋 Fila de Reprodução",
            None,
            &[],
            0,
            "A fila está completamente vazia.",
            "fila",
        );
    }
    let now = TrackLine {
        title: if queue[0].title.is_empty() {
            queue[0].query.clone()
        } else {
            queue[0].title.clone()
        },
        url: queue[0].url.clone(),
        requested_by: Some(queue[0].requested_by.clone()),
    };
    let rest: Vec<TrackLine> = queue
        .iter()
        .skip(1)
        .map(|t| TrackLine {
            title: if t.title.is_empty() {
                t.query.clone()
            } else {
                t.title.clone()
            },
            url: t.url.clone(),
            requested_by: Some(t.requested_by.clone()),
        })
        .collect();
    paged_tracks_embed(
        "queue",
        "📋 Fila de Reprodução",
        Some(&now),
        &rest,
        page,
        "A fila está completamente vazia.",
        "fila",
    )
}

pub fn playlist_tracks_embed(
    name: &str,
    tracks: &[crate::db::PlaylistTrackRow],
    page: usize,
) -> (CreateEmbed, Vec<CreateActionRow>) {
    let lines: Vec<TrackLine> = tracks
        .iter()
        .map(|r| TrackLine {
            title: r.title.clone(),
            url: r.url.clone(),
            requested_by: None,
        })
        .collect();
    paged_tracks_embed(
        "plist",
        &format!("📜 Playlist: {name}"),
        None,
        &lines,
        page,
        &format!("📭 A playlist **{name}** está vazia."),
        "playlist",
    )
}

pub fn history_embed(
    rows: &[crate::db::HistoryRow],
    page: usize,
) -> (CreateEmbed, Vec<CreateActionRow>) {
    let lines: Vec<TrackLine> = rows
        .iter()
        .map(|r| TrackLine {
            title: r
                .resolved_title
                .clone()
                .or(r.query.clone())
                .unwrap_or_else(|| "?".into()),
            url: String::new(),
            requested_by: r.requested_by.clone(),
        })
        .collect();
    let (mut e, comps) = paged_tracks_embed(
        "hist",
        "📜 Histórico",
        None,
        &lines,
        page,
        "Sem histórico.",
        "histórico",
    );
    e = e.colour(Colour::new(0x5865F2));
    (e, comps)
}

pub fn status_embed(title: &str, text: &str) -> CreateEmbed {
    CreateEmbed::new()
        .colour(Colour::new(0x5865F2))
        .title(title)
        .description(text)
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Track;

    fn track(title: &str) -> Track {
        Track {
            title: title.into(),
            url: "https://youtu.be/x".into(),
            thumbnail: None,
            uploader: "u".into(),
            duration: Some(120.0),
            is_opus: None,
            requested_by: "42".into(),
            query: "q".into(),
        }
    }

    #[test]
    fn queue_paginates() {
        let mut q = vec![track("now")];
        for i in 0..15 {
            q.push(track(&format!("t{i}")));
        }
        let (e, rows) = queue_embed(&q, 0);
        let dbg = format!("{e:?}");
        assert!(dbg.contains("Tocando Agora"));
        assert_eq!(rows.len(), 1);
    }
}
