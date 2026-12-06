//! Resolução de faixa única via `yt-dlp --dump-single-json`.
//!
//! Port do `getAudioMetadata` do JS (`src/music/resolver.js`): flags de
//! metadado de faixa única, normalização de metadados, erros traduzidos.
//! SEM cache e SEM pré-resolução (isso é Fase 2). Uma chamada por faixa.

use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::state::Track;

/// Timeout do `yt-dlp` (igual ao JS: 60 s).
pub const YTDLP_TIMEOUT: Duration = Duration::from_secs(60);

/// Semáforo global: UM yt-dlp por vez (Pi satura com challenge JS).
pub fn resolve_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(1))
}

/// Caminho de cookies do yt-dlp: `YTDLP_COOKIES_PATH` ou `cookies.txt` se existir.
#[must_use]
pub fn ytdlp_cookies_path() -> Option<String> {
    let p = std::env::var("YTDLP_COOKIES_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cookies.txt".to_string());
    Path::new(&p).exists().then_some(p)
}

/// Monta os argumentos de metadado de faixa única. `query` pode ser URL ou
/// texto (nesse caso vira `ytsearch1:termo`).
#[must_use]
pub fn single_track_args(
    query: &str,
    cookies_path: Option<&str>,
    js_runtimes: &[String],
) -> Vec<String> {
    let is_url = query.starts_with("http://") || query.starts_with("https://");
    let target = if is_url {
        query.to_string()
    } else {
        format!("ytsearch1:{query}")
    };
    let mut args: Vec<String> = Vec::with_capacity(24);
    if let Some(cookies) = cookies_path.filter(|c| !c.trim().is_empty()) {
        if Path::new(cookies).exists() {
            args.push("--cookies".into());
            args.push(cookies.into());
        }
    }
    // Metadado de faixa única: sem retries/sleep agressivos para evitar 60s+ em rede ruim.
    args.extend(
        [
            "--socket-timeout",
            "15",
            "--no-playlist",
            "-f",
            "bestaudio[acodec=opus]/bestaudio/best",
            "--dump-single-json",
            "--no-warnings",
        ]
        .iter()
        .map(ToString::to_string),
    );
    for rt in js_runtimes {
        args.push("--js-runtimes".into());
        args.push(rt.clone());
    }
    if js_runtimes.is_empty() {
        args.push("--js-runtimes".into());
        args.push("node".into());
    }
    args.push(target);
    args
}

/// Runtimes JS na ordem de preferência: deno (caminho absoluto via
/// `DENO_PATH`, ex. `/home/gahtee/.deno/bin/deno`) primeiro, node de reserva.
/// Caminho absoluto = não depende de PATH/HOME do serviço systemd. Se o deno
/// faltar, cai para node e o chamador registra aviso.
#[must_use]
pub fn js_runtimes() -> Vec<String> {
    let mut out = Vec::with_capacity(2);
    if let Ok(p) = std::env::var("DENO_PATH") {
        let p = p.trim().to_string();
        if !p.is_empty() && Path::new(&p).exists() {
            out.push(format!("deno:{p}"));
        }
    }
    out.push("node".into());
    out
}

/// Detecta se o deno configurado existe (para o aviso de fallback).
#[must_use]
pub fn deno_available() -> bool {
    std::env::var("DENO_PATH")
        .map(|p| Path::new(p.trim()).exists())
        .unwrap_or(false)
}

/// Resposta JSON do `yt-dlp --dump-single-json` (só os campos usados).
#[derive(Debug, Deserialize)]
struct YtDlpMeta {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    webpage_url: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    formats: Option<Vec<YtFormat>>,
    #[serde(default)]
    thumbnail: Option<String>,
    #[serde(default)]
    thumbnails: Option<Vec<YtThumb>>,
    #[serde(default)]
    uploader: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    duration: Option<serde_json::Value>,
    #[serde(rename = "_type", default)]
    kind: Option<String>,
    #[serde(default)]
    entries: Option<Vec<YtDlpMeta>>,
}

/// Um formato do `yt-dlp` (só o que o ffmpeg precisa: URL + headers).
#[derive(Debug, Deserialize)]
struct YtFormat {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    http_headers: Option<std::collections::HashMap<String, String>>,
}

/// Stream direto: URL do melhor áudio + headers (`-j` não traz `url` no topo
/// quando `-f bestaudio` seleciona formato; o escolhido está em `formats`).
/// Preferência: opus > qualquer áudio. Headers viram `-headers` do ffmpeg.
#[derive(Debug, Clone, Default)]
pub struct StreamTarget {
    pub url: String,
    pub headers: Option<String>,
}

fn pick_stream(data: &YtDlpMeta) -> Option<StreamTarget> {
    // 1) `url` no topo (quando o extrator já resolveu o formato).
    if let Some(u) = data.url.as_deref().map(str::trim) {
        if u.starts_with("http") && !u.contains("youtube.com/watch") {
            return Some(StreamTarget {
                url: u.to_string(),
                headers: None,
            });
        }
    }
    // 2) Melhor formato: opus primeiro, depois qualquer coisa com URL http.
    let formats = data.formats.as_ref()?;
    let pick = formats
        .iter()
        .find(|f| f.acodec.as_deref() == Some("opus") && has_http_url(f))
        .or_else(|| formats.iter().find(|f| has_http_url(f)))?;
    // Headers: só `User-Agent`. Os extras do yt-dlp (Accept, Sec-Fetch-Mode…)
    // fazem o googlevideo responder 400 e o ffmpeg não abre a URL.
    let headers = pick.http_headers.as_ref().and_then(|h| {
        h.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("User-Agent"))
            .map(|(_, v)| format!("User-Agent: {v}\r\n"))
    });
    Some(StreamTarget {
        url: pick.url.clone()?,
        headers,
    })
}

fn has_http_url(f: &YtFormat) -> bool {
    f.url.as_deref().is_some_and(|u| u.starts_with("http"))
}

#[derive(Debug, Deserialize)]
struct YtThumb {
    #[serde(default)]
    url: Option<String>,
}

fn pick_thumbnail(data: &YtDlpMeta) -> Option<String> {
    if let Some(t) = &data.thumbnail {
        let t = t.trim();
        if !t.is_empty() && t != "NA" {
            return Some(t.to_string());
        }
    }
    // `thumbnails` vem ordenado (menor → maior); o último é o maior.
    data.thumbnails
        .as_ref()?
        .iter()
        .rev()
        .find_map(|t| t.url.clone())
}

/// Página canônica (port de `resolvePageUrl` do JS).
fn resolve_page_url(data: &YtDlpMeta, query: &str) -> Option<String> {
    if let Some(page) = data.webpage_url.as_deref().map(str::trim) {
        if !page.is_empty()
            && page != "NA"
            && !page.starts_with("ytsearch")
            && !page.starts_with("scsearch")
        {
            return Some(page.to_string());
        }
    }
    if let Some(id) = &data.id {
        if id.len() == 11
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Some(format!("https://www.youtube.com/watch?v={id}"));
        }
    }
    None.or_else(|| {
        let fb = data.url.as_deref().map(str::trim).unwrap_or("");
        if fb.starts_with("http") && !fb.contains("googlevideo.com") {
            Some(fb.to_string())
        } else {
            None
        }
    })
    .or(data.webpage_url.clone())
    .filter(|p| *p != query)
}

fn parse_duration(v: Option<&serde_json::Value>) -> Option<f64> {
    match v {
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Normaliza alvo de stream para busca SoundCloud quando pedido.
#[must_use]
pub fn normalize_search_query(query: &str, soundcloud: bool) -> String {
    let q = query.trim();
    let is_url = q.starts_with("http://") || q.starts_with("https://");
    if soundcloud && !is_url {
        format!("scsearch1:{q}")
    } else {
        q.to_string()
    }
}

/// Normaliza o JSON (desembrulha busca `ytsearch1:` que volta como playlist
/// com 1 entry) em `Track` resolvida. Port de `normalizeMetadata` do JS.
/// Faixa resolvida: metadados + alvo de stream (URL direta + headers).
#[derive(Debug, Clone)]
pub struct ResolvedTrack {
    pub track: Track,
    pub stream: Option<StreamTarget>,
}

#[derive(Debug, Clone)]
pub struct PlaylistMeta {
    pub title: String,
    pub tracks: Vec<Track>,
}

fn normalize_entry(data: YtDlpMeta, query: &str, requested_by: &str) -> Option<ResolvedTrack> {
    let page_url = resolve_page_url(&data, query)?;
    let duration = parse_duration(data.duration.as_ref()).filter(|d| d.is_finite());
    let is_opus = data.acodec.as_deref().map(|c| c.trim() == "opus");
    let thumbnail = pick_thumbnail(&data);
    let stream = pick_stream(&data);
    let title = data.title.unwrap_or_else(|| "Título indisponível".into());
    let uploader = data
        .uploader
        .or(data.channel)
        .unwrap_or_else(|| "Desconhecido".into());
    Some(ResolvedTrack {
        track: Track {
            title,
            url: page_url,
            thumbnail,
            uploader,
            duration,
            is_opus,
            requested_by: requested_by.into(),
            query: query.into(),
        },
        stream,
    })
}

fn normalize(mut data: YtDlpMeta, query: &str, requested_by: &str) -> Result<ResolvedTrack> {
    if data.kind.as_deref() == Some("playlist") {
        if let Some(entries) = data.entries.take() {
            let first = entries
                .into_iter()
                .find(|e| e.webpage_url.is_some() || e.id.is_some() || e.url.is_some())
                .context(format!("Não encontrei resultado para: {query}"))?;
            data = first;
        }
    }
    normalize_entry(data, query, requested_by).context(format!(
        "Não foi possível extrair uma URL válida para: {query}"
    ))
}

/// Traduz o stderr do `yt-dlp` em erro PT-BR (port de `friendlyExtractionError`).
#[must_use]
pub fn friendly_error(stderr: &str, query: &str) -> String {
    if regex_drm(stderr) {
        return "🔒 Essa faixa é protegida por DRM e não pode ser reproduzida (comum em faixas de selo/gravadora no SoundCloud).".into();
    }
    if regex_unavailable(stderr) {
        return "🚭 Esse conteúdo está indisponível (removido, privado ou bloqueado).".into();
    }
    if regex_age(stderr) {
        return "🔞 Esse conteúdo tem restrição de idade/login e não pode ser tocado.".into();
    }
    if regex_geo(stderr) {
        return "🌍 Esse conteúdo está bloqueado na região do servidor.".into();
    }
    let first_err = stderr
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("ERROR"))
        .map(|l| l.trim_start_matches("ERROR:").trim());
    match first_err {
        Some(msg) if !msg.is_empty() => format!("Falha ao buscar \"{query}\": {msg}"),
        _ => format!("Falha ao buscar \"{query}\"."),
    }
}

fn regex_drm(s: &str) -> bool {
    s.contains("DRM protected") || s.contains("DRM-protected")
}
fn regex_unavailable(s: &str) -> bool {
    s.contains("Video unavailable")
        || s.contains("This video is private")
        || s.contains("This video is unavailable")
}
fn regex_age(s: &str) -> bool {
    s.contains("Sign in to confirm") || s.to_lowercase().contains("age-restricted")
}
fn regex_geo(s: &str) -> bool {
    s.contains("not available in your country")
        || s.to_lowercase().contains("geo")
            && (s.to_lowercase().contains("restrict") || s.to_lowercase().contains("block"))
}

fn playlist_args(
    target: &str,
    limit: usize,
    cookies_path: Option<&str>,
    js_runtimes: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(c) = cookies_path {
        if !c.is_empty() && Path::new(c).exists() {
            args.push("--cookies".into());
            args.push(c.into());
        }
    }
    for rt in js_runtimes {
        args.push("--js-runtimes".into());
        args.push(rt.clone());
    }
    args.extend([
        "--flat-playlist".into(),
        "--playlist-end".into(),
        limit.to_string(),
        "--dump-single-json".into(),
        "--no-warnings".into(),
        target.into(),
    ]);
    args
}

pub async fn resolve_playlist(
    query: &str,
    limit: usize,
    requested_by: &str,
) -> Result<PlaylistMeta> {
    let query = query.trim();
    anyhow::ensure!(!query.is_empty(), "query vazia");
    let _permit = tokio::time::timeout(YTDLP_TIMEOUT, resolve_semaphore().acquire())
        .await
        .context("fila de resolução cheia (timeout de espera)")?
        .map_err(|e| anyhow::anyhow!("semáforo de resolução: {e}"))?;
    let cookies = ytdlp_cookies_path();
    let args = playlist_args(query, limit.max(1), cookies.as_deref(), &js_runtimes());
    let out = run_ytdlp(&args, Duration::from_secs(45)).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("{}", friendly_error(&stderr, query));
    }
    let data: YtDlpMeta = serde_json::from_slice(&out.stdout).context("JSON inválido do yt-dlp")?;
    let title = data.title.clone().unwrap_or_else(|| "Playlist".into());
    let tracks = tracks_from_playlist(data, query, requested_by);
    anyhow::ensure!(
        !tracks.is_empty(),
        "Não encontrei faixas válidas para: {query}"
    );
    Ok(PlaylistMeta { title, tracks })
}

/// Extrai as faixas de um JSON de playlist (flat). Cada faixa recebe `query`
/// derivada do seu próprio vídeo (watch?v=<id>), NUNCA a url da playlist —
/// senão `start_current` resolveria a playlist inteira para toda faixa.
fn tracks_from_playlist(data: YtDlpMeta, query: &str, requested_by: &str) -> Vec<Track> {
    data.entries
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| {
            normalize_entry(e, query, requested_by).map(|mut r| {
                if !r.track.url.is_empty() {
                    r.track.query = r.track.url.clone();
                }
                r.track
            })
        })
        .collect()
}

pub async fn resolve_related(seed: &Track, requested_by: &str) -> Result<Vec<Track>> {
    // Rádio do YouTube: watch?v=<id>&list=RD<id>. Flat playlist, sem resolver cada item.
    let yt_id = crate::format::extract_youtube_id(&seed.url)
        .or_else(|| crate::format::extract_youtube_id(&seed.query));
    let target = if let Some(id) = yt_id.as_deref() {
        format!("https://www.youtube.com/watch?v={id}&list=RD{id}")
    } else if !seed.title.is_empty() && !seed.title.starts_with("⏳") {
        format!("ytsearch5:{} song", seed.title)
    } else {
        anyhow::bail!("sem seed para autoplay");
    };
    let meta = resolve_playlist(&target, 10, requested_by).await?;
    let seed_id = yt_id.unwrap_or_default();
    let mut out = Vec::new();
    for mut t in meta.tracks {
        let tid = crate::format::extract_youtube_id(&t.url).unwrap_or_default();
        if !seed_id.is_empty() && tid == seed_id {
            continue;
        }
        if t.url.is_empty() || t.title.is_empty() {
            continue;
        }
        t.requested_by.clear(); // autoplay
        t.query = t.url.clone();
        out.push(t);
        if out.len() >= 5 {
            break;
        }
    }
    anyhow::ensure!(!out.is_empty(), "autoplay sem relacionadas");
    Ok(out)
}

async fn run_ytdlp(args: &[String], timeout: Duration) -> Result<std::process::Output> {
    tokio::time::timeout(timeout, async {
        Command::new("yt-dlp")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
    })
    .await
    .context(format!(
        "yt-dlp estourou o timeout de {}s",
        timeout.as_secs()
    ))?
    .context("falha ao executar yt-dlp")
}

/// Resolve UMA faixa (URL ou busca `ytsearch1:`). UMA chamada de `yt-dlp`,
/// sem cache (Fase 2). Retorna metadados + alvo de stream.
pub async fn resolve_track(query: &str, requested_by: &str) -> Result<ResolvedTrack> {
    let query = query.trim();
    anyhow::ensure!(!query.is_empty(), "query vazia");
    let _permit = tokio::time::timeout(YTDLP_TIMEOUT, resolve_semaphore().acquire())
        .await
        .context("fila de resolução cheia (timeout de espera)")?
        .map_err(|e| anyhow::anyhow!("semáforo de resolução: {e}"))?;
    resolve_track_inner(query, requested_by).await
}

/// Corpo da resolução SEM adquirir o semáforo. Usado pelo prefetch, que já
/// segura o permit via `try_acquire` (chamar `resolve_track` aqui re-adquiriria
/// e travaria o único permit — auto-deadlock).
pub async fn resolve_track_inner(query: &str, requested_by: &str) -> Result<ResolvedTrack> {
    let query = query.trim();
    anyhow::ensure!(!query.is_empty(), "query vazia");
    let cookies = ytdlp_cookies_path();
    let runtimes = js_runtimes();
    if !deno_available() {
        warn!("DENO_PATH ausente ou inválido — usando node (mais lento no challenge)");
    }
    let args = single_track_args(query, cookies.as_deref(), &runtimes);
    let t0 = std::time::Instant::now();
    let out = run_ytdlp(&args, YTDLP_TIMEOUT).await?;
    info!("[perf] yt-dlp terminou em {:?}", t0.elapsed());

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = friendly_error(&stderr, query);
        warn!("yt-dlp falhou para {query:?}: {:.200}", stderr);
        anyhow::bail!("{msg}");
    }
    let data: YtDlpMeta = serde_json::from_slice(&out.stdout).context(format!(
        "Falha ao buscar \"{query}\": resposta inválida do extrator."
    ))?;
    let resolved = normalize(data, query, requested_by)?;
    if resolved.stream.is_none() && resolved.track.url.starts_with("http") {
        warn!("sem URL direta de stream para {query}");
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Item 2 (guarda): `run_ytdlp` usa `output()`, que mata o filho no drop
    /// do timeout. Este teste garante que o comportamento não regrida para
    /// `spawn()` (que sobreviveria ao drop e deixaria órfão).
    #[tokio::test]
    async fn run_ytdlp_kills_child_on_timeout() {
        let args = vec!["30".to_string()]; // `sleep 30`
        let t0 = std::time::Instant::now();
        let res = run_ytdlp(&args, Duration::from_millis(300)).await;
        assert!(res.is_err(), "deveria estourar o timeout");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "timeout não respeitado"
        );
        let out = std::process::Command::new("pgrep")
            .args(["-x", "sleep"])
            .output()
            .expect("pgrep");
        let pids = String::from_utf8_lossy(&out.stdout);
        let mut alive = Vec::new();
        for pid in pids.split_whitespace() {
            if let Ok(cmd) = std::fs::read_to_string(format!("/proc/{pid}/cmdline")) {
                if cmd.replace('\0', " ").trim() == "sleep 30" {
                    alive.push(pid.to_string());
                }
            }
        }
        assert!(
            alive.is_empty(),
            "processo filho sobreviveu ao timeout (órfão): {alive:?}"
        );
    }

    /// Item 7: os dois `resolve_semaphore()` (player.rs e resolve.rs) devem
    /// ser o MESMO semáforo. Antes eram `OnceLock` separados → 2 permits.
    #[test]
    fn resolve_semaphore_is_shared() {
        let a = crate::resolve::resolve_semaphore();
        let b = crate::player::resolve_semaphore_for_test();
        assert!(
            std::ptr::eq(a, b),
            "player e resolve devem compartilhar o mesmo Semaphore"
        );
    }

    #[test]
    fn args_link_vs_busca() {
        let rt = ["node".to_string()];
        let link = single_track_args("https://www.youtube.com/watch?v=abc", None, &rt);
        assert!(link.contains(&"--dump-single-json".to_string()));
        assert!(link.contains(&"--no-playlist".to_string()));
        assert_eq!(link.last().unwrap(), "https://www.youtube.com/watch?v=abc");
        assert!(!link.iter().any(|a| a == "--cookies"));
        // Sem sleep em faixa única (economiza ~4 s).
        assert!(!link.iter().any(|a| a == "--sleep-requests"));

        let busca = single_track_args("never gonna give you up", Some("cookies.txt"), &rt);
        assert_eq!(busca.last().unwrap(), "ytsearch1:never gonna give you up");
        let ci = busca.iter().position(|a| a == "--cookies").unwrap();
        assert_eq!(busca[ci + 1], "cookies.txt");
    }

    #[test]
    fn js_runtimes_order_and_fallback() {
        // Sem DENO_PATH: só node (fallback seguro).
        std::env::remove_var("DENO_PATH");
        assert_eq!(js_runtimes(), vec!["node".to_string()]);
        assert!(!deno_available());
        // DENO_PATH inexistente: ignorado, node assume.
        std::env::set_var("DENO_PATH", "/nao/existe/deno");
        assert_eq!(js_runtimes(), vec!["node".to_string()]);
        std::env::remove_var("DENO_PATH");
    }

    #[test]
    fn normalize_unwraps_search_playlist() {
        let json = serde_json::json!({
            "_type": "playlist",
            "entries": [{
                "title": "Never Gonna Give You Up",
                "webpage_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "id": "dQw4w9WgXcQ",
                "uploader": "Rick Astley",
                "acodec": "opus",
                "duration": 212.0,
                "thumbnail": "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg",
                "formats": [{
                    "url": "https://rr1.googlevideo.com/videoplayback?x",
                    "acodec": "opus",
                    "http_headers": {"User-Agent": "test"}
                }]
            }]
        });
        let data: YtDlpMeta = serde_json::from_value(json).unwrap();
        let r = normalize(data, "never gonna give you up", "u1").unwrap();
        assert_eq!(r.track.title, "Never Gonna Give You Up");
        assert_eq!(r.track.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(r.track.uploader, "Rick Astley");
        assert_eq!(r.track.is_opus, Some(true));
        assert_eq!(r.track.duration, Some(212.0));
        assert_eq!(r.track.requested_by, "u1");
        let s = r.stream.unwrap();
        assert_eq!(s.url, "https://rr1.googlevideo.com/videoplayback?x");
        assert!(s.headers.unwrap().contains("User-Agent: test"));
    }

    #[test]
    fn pick_stream_prefers_opus() {
        fn fmt(id: &str, acodec: &str) -> serde_json::Value {
            serde_json::json!({"url": format!("https://x/{id}"), "acodec": acodec})
        }
        let data: YtDlpMeta = serde_json::from_value(serde_json::json!({
            "formats": [fmt("a", "mp4a"), fmt("b", "opus")]
        }))
        .unwrap();
        assert_eq!(pick_stream(&data).unwrap().url, "https://x/b");
    }

    #[test]
    fn pick_stream_headers_only_user_agent() {
        // Só User-Agent vira header; Accept/Sec-Fetch-Mode (que causam 400 no
        // googlevideo) são descartados.
        let data: YtDlpMeta = serde_json::from_value(serde_json::json!({
            "formats": [{
                "url": "https://x/opus",
                "acodec": "opus",
                "http_headers": {
                    "User-Agent": "UA/1.0",
                    "Accept": "*/*",
                    "Accept-Language": "en",
                    "Sec-Fetch-Mode": "cors"
                }
            }]
        }))
        .unwrap();
        let h = pick_stream(&data).unwrap().headers.unwrap();
        assert_eq!(h, "User-Agent: UA/1.0\r\n");
        assert!(!h.contains("Accept"));
        assert!(!h.contains("Sec-Fetch"));
    }

    #[test]
    fn friendly_errors_ptbr() {
        assert!(friendly_error("ERROR: DRM protected content", "q").starts_with("🔒"));
        assert!(friendly_error("ERROR: Video unavailable", "q").starts_with("🚭"));
        assert!(friendly_error("ERROR: Sign in to confirm your age", "q").starts_with("🔞"));
        assert!(friendly_error("ERROR: not available in your country", "q").starts_with("🌍"));
        let generic = friendly_error("ERROR: Something broke badly", "q");
        assert!(generic.contains("\"q\"") && generic.contains("Something broke badly"));
    }

    #[test]
    fn normalize_search_query_sc() {
        assert_eq!(normalize_search_query("lofi", true), "scsearch1:lofi");
        assert_eq!(normalize_search_query("https://x", true), "https://x");
        assert_eq!(normalize_search_query("lofi", false), "lofi");
    }

    /// Bug real: playlist do YouTube — cada Track deve ter query distinta
    /// (watch?v=<id>), nunca a url da playlist (senão start_current resolve
    /// a playlist inteira para toda faixa e repete a 1ª).
    #[test]
    fn playlist_tracks_have_distinct_query_from_video_id() {
        let fixture = include_str!("../tests/fixtures/youtube_playlist_flat.json");
        let data: YtDlpMeta = serde_json::from_str(fixture).unwrap();
        let playlist_url = "https://www.youtube.com/playlist?list=PL36603197F790AD81";
        let tracks = tracks_from_playlist(data, playlist_url, "u");
        assert!(tracks.len() >= 2, "fixture deve ter >= 2 faixas");
        // Cada query deve ser a watch url do próprio vídeo, nunca a da playlist.
        for t in &tracks {
            assert!(
                t.query.starts_with("https://www.youtube.com/watch?v="),
                "query deve ser watch?v=<id>, veio: {}",
                t.query
            );
            assert!(
                !t.query.contains("list="),
                "query NÃO pode ser a url da playlist: {}",
                t.query
            );
        }
        // Queries distintas (não pode repetir a 1ª faixa para todas).
        let uniq: std::collections::HashSet<_> = tracks.iter().map(|t| t.query.clone()).collect();
        assert_eq!(uniq.len(), tracks.len(), "queries devem ser distintas");
    }
}
