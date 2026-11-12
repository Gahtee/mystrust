//! Resolução de faixa única via `yt-dlp --dump-single-json`.
//!
//! Port do `getAudioMetadata` do JS (`src/music/resolver.js`): flags de
//! metadado de faixa única, normalização de metadados, erros traduzidos.
//! SEM cache e SEM pré-resolução (isso é Fase 2). Uma chamada por faixa.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::process::Command;
use tracing::{info, warn};

use crate::state::Track;

/// Timeout do `yt-dlp` (igual ao JS: 60 s).
pub const YTDLP_TIMEOUT: Duration = Duration::from_secs(60);

/// Monta os argumentos de metadado de faixa única. `query` pode ser URL ou
/// texto (nesse caso vira `ytsearch1:termo`).
///
/// SEM `--sleep-requests` (é metadado unitário, não set/playlist — economiza
/// ~4 s de sleeps forçados entre as 4 requisições de player API).
/// `js_runtimes`: flags `--js-runtimes` prontas (ex. `deno:/abs/path`,
/// `node`); o yt-dlp tenta na ordem e cai para o próximo se falhar.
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
    if let Some(cookies) = cookies_path {
        args.push("--cookies".into());
        args.push(cookies.into());
    }
    args.extend(
        [
            "--retries",
            "10",
            "--fragment-retries",
            "10",
            "--retry-sleep",
            "http:exp=1:10",
            "--retry-sleep",
            "fragment:exp=1:10",
            "--socket-timeout",
            "30",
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
        // Segurança: nunca sem runtime (o challenge falharia de outro jeito).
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
    let headers = pick.http_headers.as_ref().map(|h| {
        h.iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n"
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

/// Normaliza o JSON (desembrulha busca `ytsearch1:` que volta como playlist
/// com 1 entry) em `Track` resolvida. Port de `normalizeMetadata` do JS.
/// Faixa resolvida: metadados + alvo de stream (URL direta + headers).
pub struct ResolvedTrack {
    pub track: Track,
    pub stream: Option<StreamTarget>,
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
    let page_url = resolve_page_url(&data, query).context(format!(
        "Não foi possível extrair uma URL válida para: {query}"
    ))?;
    let duration = parse_duration(data.duration.as_ref()).filter(|d| d.is_finite());
    let is_opus = data.acodec.as_deref().map(|c| c.trim() == "opus");
    let thumbnail = pick_thumbnail(&data);
    let stream = pick_stream(&data);
    let title = data.title.unwrap_or_else(|| "Título indisponível".into());
    let uploader = data
        .uploader
        .or(data.channel)
        .unwrap_or_else(|| "Desconhecido".into());
    Ok(ResolvedTrack {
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

/// Resolve UMA faixa (URL ou busca `ytsearch1:`). UMA chamada de `yt-dlp`,
/// sem cache (Fase 2). Retorna metadados + alvo de stream.
pub async fn resolve_track(query: &str, requested_by: &str) -> Result<ResolvedTrack> {
    let query = query.trim();
    anyhow::ensure!(!query.is_empty(), "query vazia");
    let cookies = Path::new("cookies.txt");
    let cookies_path = cookies.exists().then_some("cookies.txt");
    let runtimes = js_runtimes();
    if !deno_available() {
        warn!("DENO_PATH ausente ou inválido — usando node (mais lento no challenge)");
    }
    let args = single_track_args(query, cookies_path, &runtimes);
    let t0 = std::time::Instant::now();
    let out = tokio::time::timeout(YTDLP_TIMEOUT, async {
        Command::new("yt-dlp")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
    })
    .await
    .context("yt-dlp estourou o timeout de 60 s")?
    .context("falha ao executar yt-dlp")?;
    info!("[perf] yt-dlp terminado em {:?}", t0.elapsed());

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = friendly_error(&stderr, query);
        warn!("yt-dlp falhou para {query:?}: {stderr:.200}");
        anyhow::bail!("{msg}");
    }
    let data: YtDlpMeta = serde_json::from_slice(&out.stdout).context(format!(
        "Falha ao buscar \"{query}\": resposta inválida do extrator."
    ))?;
    normalize(data, query, requested_by)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn friendly_errors_ptbr() {
        assert!(friendly_error("ERROR: DRM protected content", "q").starts_with("🔒"));
        assert!(friendly_error("ERROR: Video unavailable", "q").starts_with("🚭"));
        assert!(friendly_error("ERROR: Sign in to confirm your age", "q").starts_with("🔞"));
        assert!(friendly_error("ERROR: not available in your country", "q").starts_with("🌍"));
        let generic = friendly_error("ERROR: Something broke badly", "q");
        assert!(generic.contains("\"q\"") && generic.contains("Something broke badly"));
    }
}
