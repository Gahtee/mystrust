//! Formatação de tempo e parsing de seek — porte fiel de `format.js` do bot JS.
//!
//! Regras (verificadas contra o teste `parseSeekInput` em `test/smoke.js`):
//! - `"15"` → 15 min (número sozinho = minutos, convenção do bot).
//! - `"00:15"` → 15 s (primeiro segmento zero ⇒ segundos).
//! - `"1:30"` → 90 s; `"1:12:14"` → 4334 s.
//! - Entrada inválida ou vazia → `None`.

/// `mm:ss` ou `m:ss`. `None`/infinito vira `"--:--"`.
#[must_use]
pub fn format_time(total_seconds: Option<f64>) -> String {
    let Some(secs) = total_seconds else {
        return "--:--".to_string();
    };
    if !secs.is_finite() {
        return "--:--".to_string();
    }
    let m = (secs / 60.0).floor() as i64;
    let s = (secs % 60.0).floor() as i64;
    format!("{m}:{s:02}")
}

/// Barra de progresso do painel "tocando agora" (20 blocos por padrão).
#[must_use]
pub fn progress_bar(elapsed_sec: f64, total_sec: f64, size: usize) -> String {
    if !total_sec.is_finite() || total_sec <= 0.0 || size == 0 {
        return "▬".repeat(size.max(20));
    }
    let ratio = (elapsed_sec / total_sec).clamp(0.0, 1.0);
    let pos = ((ratio * (size as f64 - 1.0)).round() as usize).min(size - 1);
    let mut out = String::with_capacity(size * "▬".len());
    for i in 0..size {
        out.push_str(if i == pos { "🔵" } else { "▬" });
    }
    out
}

/// Converte string de tempo para segundos (regras acima). `None` = inválido.
#[must_use]
pub fn parse_seek_input(input: &str) -> Option<u64> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if !input.contains(':') {
        return input
            .parse::<i64>()
            .ok()
            .filter(|&n| n >= 0)
            .map(|n| u64::try_from(n).unwrap_or(0) * 60);
    }
    let mut parts: Vec<i64> = Vec::new();
    for p in input.split(':') {
        // `parse::<i64>` aceita `+`/espaço; o JS aceitava `parseInt`.
        // Rejeita segmento vazio para não mascarar erro de digitação.
        if p.trim().is_empty() {
            return None;
        }
        parts.push(p.trim().parse::<i64>().ok()?);
    }
    match parts.as_slice() {
        [h, m, s] => {
            if *h < 0 || *m < 0 || *s < 0 {
                return None;
            }
            Some(
                u64::try_from(*h).ok()? * 3600
                    + u64::try_from(*m).ok()? * 60
                    + u64::try_from(*s).ok()?,
            )
        }
        [a, b] => {
            if *a < 0 || *b < 0 {
                return None;
            }
            if *a == 0 {
                u64::try_from(*b).ok()
            } else {
                Some(u64::try_from(*a).ok()? * 60 + u64::try_from(*b).ok()?)
            }
        }
        _ => None,
    }
}

/// Formata número de FX sem zeros à toa (`6` → `"6"`, `1.25` → `"1.25"`).
#[must_use]
pub fn format_fx(value: f64) -> String {
    let rounded = (value * 100.0).round() / 100.0;
    if rounded.fract() == 0.0 {
        format!("{}", rounded as i64)
    } else {
        let s = format!("{rounded:.2}");
        s.trim_end_matches('0').to_string()
    }
}

/// Limites/constantes partilhados da fila.
pub const MAX_QUEUE: usize = 500;
pub const PLAYLIST_FETCH_MAX: usize = 500;
pub const YOUTUBE_PLAYLIST_FETCH_MAX: usize = 100;
pub const RADIO_FETCH_MAX: usize = 50;

/// Retorna o valor bruto do parâmetro `list=` de uma URL (preserva case —
/// IDs de rádio começam com `RD` maiúsculo).
#[must_use]
pub fn get_list_param(url: &str) -> Option<String> {
    // Primeiro tenta parse como URL absoluta.
    if let Some(q) = url.split('?').nth(1) {
        let query = q.split('#').next().unwrap_or(q);
        for pair in query.split('&') {
            let mut kv = pair.splitn(2, '=');
            if kv.next() == Some("list") {
                return kv.next().map(str::to_string);
            }
        }
        return None;
    }
    None
}

/// Rádio = Mix gerado: `watch?v=X&list=RDX` (YouTube e YT Music usam `RD...`).
#[must_use]
pub fn is_radio_url(url: &str) -> bool {
    get_list_param(url).is_some_and(|list| list.starts_with("RD"))
}

/// Playlist/rádio do YouTube (conta no limite de 100 do YouTube).
#[must_use]
pub fn is_youtube_collection_url(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    let yt =
        u.contains("youtube.com/") || u.contains("youtu.be/") || u.contains("music.youtube.com/");
    yt && (is_radio_url(url) || get_list_param(url).is_some())
}

#[must_use]
pub fn extract_youtube_id(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    // youtu.be/<id>
    if let Some(i) = url.find("youtu.be/") {
        let id = url[i + 9..]
            .split(['?', '&', '/', '#'])
            .next()
            .unwrap_or("");
        if id.len() >= 8 {
            return Some(id.to_string());
        }
    }
    // /shorts/<id> or /embed/<id>
    for pat in ["/shorts/", "/embed/"] {
        if let Some(i) = url.find(pat) {
            let id = url[i + pat.len()..]
                .split(['?', '&', '/', '#'])
                .next()
                .unwrap_or("");
            if id.len() >= 8 {
                return Some(id.to_string());
            }
        }
    }
    // v=<id>
    if let Some(i) = url.find("v=") {
        let id = url[i + 2..]
            .split(['?', '&', '/', '#'])
            .next()
            .unwrap_or("");
        if id.len() >= 8 {
            return Some(id.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // Casos portados de test/smoke.js do bot JS (bloco "parseSeekInput").
    #[test]
    fn seek_cases_from_js_smoke() {
        let cases: &[(&str, Option<u64>)] = &[
            ("15", Some(900)),
            ("1:30", Some(90)),
            ("10:20", Some(620)),
            ("1:12:14", Some(4334)),
            ("00:15", Some(15)),
            ("00:00:15", Some(15)),
            ("abc", None),
            ("", None),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_seek_input(input), *expected, "input={input:?}");
        }
    }

    #[test]
    fn format_time_basic() {
        assert_eq!(format_time(Some(90.0)), "1:30");
        assert_eq!(format_time(Some(65.7)), "1:05");
        assert_eq!(format_time(None), "--:--");
        assert_eq!(format_time(Some(f64::NAN)), "--:--");
    }

    #[test]
    fn radio_url_detection() {
        assert!(is_radio_url(
            "https://www.youtube.com/watch?v=aqz-KE-bpKQ&list=RDaqz-KE-bpKQ"
        ));
        assert!(is_radio_url(
            "https://music.youtube.com/watch?v=xyz123abc45&list=RDxyz123abc45"
        ));
        assert!(!is_radio_url(
            "https://www.youtube.com/playlist?list=PL1234567890abcdef"
        ));
        assert!(!is_radio_url(
            "https://music.youtube.com/playlist?list=OLAK5uy_test123"
        ));
        assert!(!is_radio_url("judas lady gaga"));
        assert_eq!(get_list_param("sem-list"), None);
    }
}
