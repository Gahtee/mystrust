//! Resolução de links Spotify em queries de busca (YouTube via yt-dlp).
//! API oficial com client credentials quando configurada; fallback embed (~100 faixas).

use anyhow::{Context, Result};
use serde::Deserialize;
use std::sync::OnceLock;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::warn;

use crate::state::Track;

#[derive(Clone, Debug)]
pub struct SpotifyRef {
    pub kind: String,
    pub id: String,
}

#[derive(Clone, Debug)]
pub struct SpotifyResolved {
    pub title: String,
    pub tracks: Vec<Track>,
    pub source: &'static str,
    pub total: Option<usize>,
}

#[derive(Deserialize)]
struct TokenResp {
    access_token: String,
    expires_in: Option<u64>,
}

struct TokenCache {
    token: String,
    expires_at: std::time::Instant,
}

fn token_cache() -> &'static Mutex<Option<TokenCache>> {
    static C: OnceLock<Mutex<Option<TokenCache>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

pub fn parse_spotify_ref(input: &str) -> Option<SpotifyRef> {
    let s = input.trim();
    if let Some(rest) = s.strip_prefix("spotify:") {
        let mut parts = rest.split(':');
        let kind = parts.next()?;
        let id = parts.next()?;
        if parts.next().is_some() || id.len() < 10 {
            return None;
        }
        if matches!(
            kind,
            "track" | "album" | "playlist" | "artist" | "episode" | "show"
        ) {
            return Some(SpotifyRef {
                kind: kind.to_string(),
                id: id.to_string(),
            });
        }
    }
    let url = s.split('?').next().unwrap_or(s);
    for kind in ["track", "album", "playlist", "artist", "episode", "show"] {
        let needle = format!("open.spotify.com/{kind}/");
        if let Some(i) = url.find(&needle) {
            let rest = &url[i + needle.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if id.len() >= 10 {
                return Some(SpotifyRef {
                    kind: kind.to_string(),
                    id,
                });
            }
        }
        let needle = "open.spotify.com/intl-";
        if let Some(i) = url.find(needle) {
            let after = &url[i + needle.len()..];
            if let Some(slash) = after.find('/') {
                let after_locale = &after[slash + 1..];
                if let Some(rest) = after_locale.strip_prefix(&format!("{kind}/")) {
                    let id: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .collect();
                    if id.len() >= 10 {
                        return Some(SpotifyRef {
                            kind: kind.to_string(),
                            id,
                        });
                    }
                }
            }
        }
    }
    None
}

pub fn is_spotify_url(input: &str) -> bool {
    parse_spotify_ref(input).is_some()
}

pub fn spotify_creds() -> Option<(String, String)> {
    let id = std::env::var("SPOTIFY_CLIENT_ID").ok()?.trim().to_string();
    let secret = std::env::var("SPOTIFY_CLIENT_SECRET")
        .ok()?
        .trim()
        .to_string();
    if id.is_empty() || secret.is_empty() {
        None
    } else {
        Some((id, secret))
    }
}

async fn curl_json(args: &[&str]) -> Result<serde_json::Value> {
    let mut full: Vec<&str> = vec!["-sS", "--max-time", "15"];
    full.extend_from_slice(args);
    let out = Command::new("curl")
        .args(&full)
        .output()
        .await
        .context("falha ao executar curl")?;
    if !out.status.success() {
        anyhow::bail!("curl falhou: {}", String::from_utf8_lossy(&out.stderr));
    }
    serde_json::from_slice(&out.stdout).context("resposta JSON inválida")
}

async fn curl_text(args: &[&str]) -> Result<String> {
    let mut full: Vec<&str> = vec!["-sS", "--max-time", "15"];
    full.extend_from_slice(args);
    let out = Command::new("curl")
        .args(&full)
        .output()
        .await
        .context("falha ao executar curl")?;
    if !out.status.success() {
        anyhow::bail!("curl falhou: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

async fn spotify_token() -> Result<String> {
    let (id, secret) = spotify_creds().context("SPOTIFY_CLIENT_ID/SECRET ausentes")?;
    {
        let cache = token_cache().lock().await;
        if let Some(c) = cache.as_ref() {
            if c.expires_at > std::time::Instant::now() + std::time::Duration::from_secs(60) {
                return Ok(c.token.clone());
            }
        }
    }
    let resp = curl_json(&[
        "-sS",
        "-X",
        "POST",
        "https://accounts.spotify.com/api/token",
        "-H",
        "Content-Type: application/x-www-form-urlencoded",
        "-u",
        &format!("{id}:{secret}"),
        "-d",
        "grant_type=client_credentials",
    ])
    .await?;
    let tok: TokenResp = serde_json::from_value(resp).context("token Spotify inválido")?;
    let ttl = tok.expires_in.unwrap_or(3600);
    let mut cache = token_cache().lock().await;
    *cache = Some(TokenCache {
        token: tok.access_token.clone(),
        expires_at: std::time::Instant::now()
            + std::time::Duration::from_secs(ttl.saturating_sub(60)),
    });
    Ok(tok.access_token)
}

async fn api_get(path: &str, token: &str) -> Result<serde_json::Value> {
    let url = format!("https://api.spotify.com/v1{path}");
    let auth = format!("Authorization: Bearer {token}");
    curl_json(&[
        "-sS",
        "-H",
        &auth,
        "-H",
        "Accept-Language: pt-BR,pt;q=0.9,en;q=0.8",
        &url,
    ])
    .await
}

fn clean_name(s: &str) -> String {
    s.replace('\u{00A0}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn artist_names(v: &serde_json::Value) -> String {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.get("name").and_then(|n| n.as_str()))
                .map(clean_name)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn track_to_query(title: &str, artist: &str, requested_by: &str) -> Option<Track> {
    let title = clean_name(title);
    if title.is_empty() {
        return None;
    }
    let artist = clean_name(artist);
    let query = if artist.is_empty() {
        title.clone()
    } else {
        format!("{title} - {artist}")
    };
    let mut t = Track::pending(&query, requested_by);
    t.title = title;
    t.uploader = if artist.is_empty() {
        "Spotify".into()
    } else {
        artist
    };
    t.url.clear();
    t.query = query;
    Some(t)
}

fn playlist_item_to_track(item: &serde_json::Value, requested_by: &str) -> Option<Track> {
    if let Some(t) = item.get("track").filter(|v| v.is_object()) {
        if t.get("is_local").and_then(|v| v.as_bool()).unwrap_or(false) {
            return None;
        }
        let title = t.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let artist = artist_names(t.get("artists").unwrap_or(&serde_json::Value::Null));
        return track_to_query(title, &artist, requested_by);
    }
    if let Some(e) = item.get("episode").filter(|v| v.is_object()) {
        let title = e.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let artist = e
            .get("show")
            .and_then(|s| s.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return track_to_query(title, artist, requested_by);
    }
    None
}

async fn resolve_via_api(r: &SpotifyRef, requested_by: &str) -> Result<SpotifyResolved> {
    let token = spotify_token().await?;
    match r.kind.as_str() {
        "track" => {
            let t = api_get(&format!("/tracks/{}?market=BR", r.id), &token).await?;
            let artist = artist_names(t.get("artists").unwrap_or(&serde_json::Value::Null));
            let tr = track_to_query(
                t.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                &artist,
                requested_by,
            )
            .context("faixa Spotify indisponível")?;
            let title = tr.title.clone();
            Ok(SpotifyResolved {
                title,
                tracks: vec![tr],
                source: "api",
                total: Some(1),
            })
        }
        "episode" => {
            let e = api_get(&format!("/episodes/{}?market=BR", r.id), &token).await?;
            let artist = e
                .get("show")
                .and_then(|s| s.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let tr = track_to_query(
                e.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                artist,
                requested_by,
            )
            .context("episódio Spotify indisponível")?;
            Ok(SpotifyResolved {
                title: tr.title.clone(),
                tracks: vec![tr],
                source: "api",
                total: Some(1),
            })
        }
        "playlist" => {
            let meta = api_get(
                &format!("/playlists/{}?fields=name,tracks(total)&market=BR", r.id),
                &token,
            )
            .await?;
            let name = clean_name(
                meta.get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Playlist Spotify"),
            );
            let total = meta
                .get("tracks")
                .and_then(|t| t.get("total"))
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let mut tracks = Vec::new();
            let mut offset = 0usize;
            loop {
                let page = api_get(&format!("/playlists/{}/tracks?market=BR&limit=100&offset={offset}&fields=total,items(track(name,artists(name),is_local),episode(name,show(name)))", r.id), &token).await?;
                let items = page
                    .get("items")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if items.is_empty() {
                    break;
                }
                for it in &items {
                    if let Some(t) = playlist_item_to_track(it, requested_by) {
                        tracks.push(t);
                    }
                }
                offset += items.len();
                let page_total = page
                    .get("total")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize)
                    .or(total);
                if page_total.is_some_and(|t| offset >= t) {
                    break;
                }
                if offset >= 2000 {
                    break;
                } // safety cap far above typical; manager may cap queue
            }
            anyhow::ensure!(!tracks.is_empty(), "playlist Spotify vazia ou indisponível");
            Ok(SpotifyResolved {
                title: name,
                tracks,
                source: "api",
                total,
            })
        }
        "album" => {
            let meta = api_get(
                &format!("/albums/{}?fields=name,total_tracks&market=BR", r.id),
                &token,
            )
            .await?;
            let name = clean_name(
                meta.get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Álbum Spotify"),
            );
            let total = meta
                .get("total_tracks")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let mut tracks = Vec::new();
            let mut offset = 0usize;
            loop {
                let page = api_get(
                    &format!("/albums/{}/tracks?market=BR&limit=50&offset={offset}", r.id),
                    &token,
                )
                .await?;
                let items = page
                    .get("items")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if items.is_empty() {
                    break;
                }
                for t in &items {
                    let artist = artist_names(t.get("artists").unwrap_or(&serde_json::Value::Null));
                    if let Some(tr) = track_to_query(
                        t.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                        &artist,
                        requested_by,
                    ) {
                        tracks.push(tr);
                    }
                }
                offset += items.len();
                let page_total = page
                    .get("total")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize)
                    .or(total);
                if page_total.is_some_and(|t| offset >= t) {
                    break;
                }
                if offset >= 2000 {
                    break;
                }
            }
            anyhow::ensure!(!tracks.is_empty(), "álbum Spotify vazio ou indisponível");
            Ok(SpotifyResolved {
                title: name,
                tracks,
                source: "api",
                total,
            })
        }
        "artist" => {
            let data = api_get(&format!("/artists/{}/top-tracks?market=BR", r.id), &token).await?;
            let items = data
                .get("tracks")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut tracks = Vec::new();
            for t in &items {
                let artist = artist_names(t.get("artists").unwrap_or(&serde_json::Value::Null));
                if let Some(tr) = track_to_query(
                    t.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    &artist,
                    requested_by,
                ) {
                    tracks.push(tr);
                }
            }
            anyhow::ensure!(
                !tracks.is_empty(),
                "sem faixas para esse artista no Spotify"
            );
            let name = tracks
                .first()
                .map(|t| t.uploader.clone())
                .unwrap_or_else(|| "Artista".into());
            Ok(SpotifyResolved {
                title: name,
                tracks,
                source: "api",
                total: None,
            })
        }
        "show" => {
            let meta = api_get(
                &format!("/shows/{}?fields=name,total_episodes&market=BR", r.id),
                &token,
            )
            .await?;
            let name = clean_name(
                meta.get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Podcast Spotify"),
            );
            let mut tracks = Vec::new();
            let mut offset = 0usize;
            loop {
                let page = api_get(
                    &format!(
                        "/shows/{}/episodes?market=BR&limit=50&offset={offset}",
                        r.id
                    ),
                    &token,
                )
                .await?;
                let items = page
                    .get("items")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if items.is_empty() {
                    break;
                }
                for e in &items {
                    if let Some(tr) = track_to_query(
                        e.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                        &name,
                        requested_by,
                    ) {
                        tracks.push(tr);
                    }
                }
                offset += items.len();
                let page_total = page
                    .get("total")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                if page_total.is_some_and(|t| offset >= t) {
                    break;
                }
                if offset >= 2000 {
                    break;
                }
            }
            anyhow::ensure!(!tracks.is_empty(), "podcast Spotify vazio ou indisponível");
            Ok(SpotifyResolved {
                title: name,
                tracks,
                source: "api",
                total: None,
            })
        }
        _ => anyhow::bail!("tipo Spotify não suportado"),
    }
}

fn parse_embed_entity(html: &str) -> Result<serde_json::Value> {
    let marker = "<script id=\"__NEXT_DATA__\" type=\"application/json\">";
    let start = html
        .find(marker)
        .context("embed Spotify em formato inesperado")?
        + marker.len();
    let rest = &html[start..];
    let end = rest
        .find("</script>")
        .context("embed Spotify sem fechamento")?;
    let data: serde_json::Value =
        serde_json::from_str(&rest[..end]).context("JSON embed Spotify inválido")?;
    let entity = data
        .pointer("/props/pageProps/state/data/entity")
        .cloned()
        .context("entity Spotify ausente")?;
    if entity.get("title").and_then(|v| v.as_str()).is_none() {
        anyhow::bail!("link Spotify indisponível");
    }
    Ok(entity)
}

fn entity_to_tracks(entity: &serde_json::Value, requested_by: &str) -> Result<SpotifyResolved> {
    let title = clean_name(
        entity
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Spotify"),
    );
    if let Some(list) = entity.get("trackList").and_then(|v| v.as_array()) {
        let mut tracks = Vec::new();
        for t in list {
            let ttitle = t.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let artist = clean_name(t.get("subtitle").and_then(|v| v.as_str()).unwrap_or(""));
            if let Some(tr) = track_to_query(ttitle, &artist, requested_by) {
                tracks.push(tr);
            }
        }
        anyhow::ensure!(!tracks.is_empty(), "coleção Spotify vazia ou indisponível");
        return Ok(SpotifyResolved {
            title,
            tracks,
            source: "embed",
            total: None,
        });
    }
    let artist = entity
        .get("artists")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.get("name").and_then(|n| n.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .or_else(|| {
            entity
                .get("subtitle")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    let tr = track_to_query(
        entity.get("title").and_then(|v| v.as_str()).unwrap_or(""),
        &artist,
        requested_by,
    )
    .context("faixa Spotify indisponível")?;
    Ok(SpotifyResolved {
        title: tr.title.clone(),
        tracks: vec![tr],
        source: "embed",
        total: Some(1),
    })
}

async fn resolve_via_embed(r: &SpotifyRef, requested_by: &str) -> Result<SpotifyResolved> {
    let url = format!("https://open.spotify.com/embed/{}/{}", r.kind, r.id);
    let html = curl_text(&[
        "-sS",
        "-L",
        "-H",
        "User-Agent: Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120 Safari/537.36",
        "-H",
        "Accept-Language: pt-BR,pt;q=0.9,en;q=0.8",
        &url,
    ])
    .await?;
    let entity = parse_embed_entity(&html)?;
    entity_to_tracks(&entity, requested_by)
}

pub async fn resolve_spotify(input: &str, requested_by: &str) -> Result<SpotifyResolved> {
    let r = parse_spotify_ref(input).context("não é link Spotify")?;
    if spotify_creds().is_some() {
        match resolve_via_api(&r, requested_by).await {
            Ok(res) => return Ok(res),
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("rejeitou") || msg.contains("indisponível") || msg.contains("vazia")
                {
                    return Err(e);
                }
                warn!("Spotify API falhou, fallback embed: {msg}");
            }
        }
    } else {
        warn!("Spotify sem SPOTIFY_CLIENT_ID/SECRET — usando embed (pode limitar em ~100 faixas)");
    }
    resolve_via_embed(&r, requested_by).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Item 10: `curl_json` deve aplicar `--max-time` por conta própria
    /// (não pendurar forever). Usa IP não roteável que aceita conexão mas
    /// nunca responde; sem `--max-time` interno, pendura.
    #[tokio::test]
    async fn curl_json_respects_max_time() {
        let t0 = std::time::Instant::now();
        // 10.255.255.1:81 nunca responde; sem max-time interno, pendura.
        let res = curl_json(&["-sS", "http://10.255.255.1:81/"]).await;
        assert!(res.is_err(), "curl deveria falhar (timeout)");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(20),
            "curl demorou demais: {:?}",
            t0.elapsed()
        );
    }
}
