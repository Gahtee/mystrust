//! Fonte de PCM da Fase 1: `ffmpeg` lê a URL direta e entrega `s16le 48 kHz estéreo`.
//!
//! # Modelo de threads (onde o `read` bloqueante roda)
//!
//! O songbird decodifica dentro da **thread síncrona do mixer** (`WorkerThread`,
//! `songbird-0.6.1/src/driver/scheduler/live.rs`): uma `std::thread` dedicada
//! por sessão de voz que chama `mix_tracks` em loop e, dentro dele,
//! `symphonia::read()` → nosso `Read::read` → `ChildStdout::read` (bloqueante).
//! Essa thread NÃO é do runtime tokio — bloquear nela atrasa só o próprio
//! mix (uma iteração de 20 ms por vez), sem travar comandos, gateway ou
//! outras guilds. É o mesmo padrão do adapter `child.rs` do próprio songbird.
//!
//! Buffer: o `read` pede ao pipe só o necessário para o pedido atual (o mixer
//! pede em blocos de ~20 ms ≈ 7680 bytes de `f32` = 3840 bytes de `s16le`);
//! nunca acumulamos mais que um pedido + sobra de 1 frame.

use std::io::{Read, Result as IoResult, Seek, SeekFrom};
use std::process::{Child, ChildStdout, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use symphonia::core::io::MediaSource;
use tracing::{info, warn};

/// Filtros de áudio aplicados via ffmpeg (restart ao mudar). Bass é aplicado em PCM ao vivo.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioFx {
    pub nightcore_rate: f32,
}

impl AudioFx {
    #[must_use]
    pub fn from_state(nightcore_rate: f32) -> Self {
        let nc = if nightcore_rate > 0.0 {
            nightcore_rate
        } else {
            1.0
        };
        Self {
            nightcore_rate: nc.clamp(0.5, 3.0),
        }
    }

    #[must_use]
    pub fn ffmpeg_af(&self) -> Option<String> {
        if (self.nightcore_rate - 1.0).abs() <= 0.001 {
            return None;
        }
        let r = self.nightcore_rate;
        let mut tempo = r;
        let mut chain = vec![format!("asetrate=48000*{r:.5}")];
        while tempo > 2.0 {
            chain.push("atempo=2.0".into());
            tempo /= 2.0;
        }
        while tempo < 0.5 {
            chain.push("atempo=0.5".into());
            tempo /= 0.5;
        }
        if (tempo - 1.0).abs() > 0.001 {
            chain.push(format!("atempo={tempo:.5}"));
        }
        chain.push("aresample=48000".into());
        Some(chain.join(","))
    }
}

// 1 - exp(-2*pi*110/48000), lowpass para bass boost.
const BASS_ALPHA: f32 = 0.0142963;

#[derive(Debug)]
struct BassFilter {
    db_milli: i32,
    boost: f32,
    lp: [f32; 2],
}

impl BassFilter {
    fn new() -> Self {
        Self {
            db_milli: 0,
            boost: 0.0,
            lp: [0.0; 2],
        }
    }

    fn update(&mut self, db_milli: i32) {
        if db_milli == self.db_milli {
            return;
        }
        self.db_milli = db_milli;
        self.boost = if db_milli <= 0 {
            0.0
        } else {
            10f32.powf(db_milli as f32 / 1000.0 / 20.0) - 1.0
        };
    }

    #[inline]
    fn apply(&mut self, s: f32, ch: usize) -> f32 {
        self.lp[ch] += BASS_ALPHA * (s - self.lp[ch]);
        if self.boost == 0.0 {
            s
        } else {
            s + self.boost * self.lp[ch]
        }
    }
}

/// Ganhos/filtros ao vivo lidos por atômicos.
#[derive(Debug, Default)]
pub struct LiveGains {
    pub music_gain_milli: AtomicU32,
    pub bass_db_milli: AtomicI32,
}

impl LiveGains {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            music_gain_milli: AtomicU32::new(1000),
            bass_db_milli: AtomicI32::new(0),
        })
    }

    pub fn set_bass_db(&self, db: f32) {
        let milli = (db.max(0.0) * 1000.0) as i32;
        self.bass_db_milli.store(milli, Ordering::Relaxed);
    }

    #[must_use]
    pub fn apply(&self, sample: i16) -> i16 {
        let g = self.music_gain_milli.load(Ordering::Relaxed);
        if g == 1000 {
            return sample;
        }
        let scaled = i64::from(sample) * i64::from(g.min(4000)) / 1000;
        scaled.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
    }
}

/// Dono dos processos filhos de UMA faixa: mata tudo no `Drop` e no `kill_now`.
///
/// `std::process::Child` (não tokio): o `spawn` é só fork/exec (rápido, pode
/// rodar em contexto async) e o `kill` é um sinal (instantâneo). O `wait` com
/// timeout usa `try_wait` em loop async, sem bloquear thread nenhuma.
pub struct ChildGuard {
    label: String,
    ffmpeg: Option<Child>,
    fallback_ytdlp: Option<Child>,
}

impl ChildGuard {
    #[must_use]
    pub fn new(label: &str) -> Self {
        Self {
            label: label.into(),
            ffmpeg: None,
            fallback_ytdlp: None,
        }
    }

    pub fn set_ffmpeg(&mut self, child: Child) {
        if let Some(old) = self.ffmpeg.replace(child) {
            kill_sync("ffmpeg-antigo", old);
        }
    }

    pub fn set_fallback_ytdlp(&mut self, child: Child) {
        if let Some(old) = self.fallback_ytdlp.replace(child) {
            kill_sync("yt-dlp-antigo", old);
        }
    }

    /// Mata os filhos agora (skip/stop/erro). O `Drop` repete por segurança.
    pub async fn kill_now(&mut self) {
        if let Some(c) = self.ffmpeg.take() {
            kill_and_reap("ffmpeg", c).await;
        }
        if let Some(c) = self.fallback_ytdlp.take() {
            kill_and_reap("yt-dlp-fallback", c).await;
        }
        info!("[perf] processos da faixa '{}' encerrados", self.label);
    }

    /// Há algum filho vivo? (para o relatório de órfãos)
    #[must_use]
    pub fn has_children(&mut self) -> bool {
        let mut alive = false;
        for slot in [&mut self.ffmpeg, &mut self.fallback_ytdlp].into_iter() {
            if let Some(c) = slot.as_mut() {
                match c.try_wait() {
                    Ok(None) => alive = true,
                    Ok(Some(_)) => {
                        *slot = None;
                    }
                    Err(_) => alive = true,
                }
            }
        }
        alive
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // `Drop` é síncrono: `kill()` é só um sinal, sem espera. O `wait`
        // fica por conta do reaper (`kill_now` é o caminho preferido).
        for (name, slot) in [
            ("ffmpeg", &mut self.ffmpeg),
            ("yt-dlp", &mut self.fallback_ytdlp),
        ] {
            if let Some(mut child) = slot.take() {
                if matches!(child.try_wait(), Ok(None)) {
                    warn!(
                        "{name} pid={:?} morto no Drop (faixa '{}')",
                        child.id(),
                        self.label
                    );
                    let _ = child.kill();
                }
            }
        }
    }
}

fn kill_sync(name: &str, mut child: Child) {
    if matches!(child.try_wait(), Ok(None)) {
        warn!("{name} substituído ainda vivo — kill");
        let _ = child.kill();
        let _ = child.wait();
    }
}

async fn kill_and_reap(name: &str, mut child: Child) {
    let pid = child.id();
    match child.try_wait() {
        Ok(Some(status)) => {
            info!("[perf] {name} pid={pid} já havia saído: {status}");
            return;
        }
        Ok(None) => {}
        Err(e) => {
            warn!("{name} pid={pid} try_wait falhou: {e:#}");
            return;
        }
    }
    if let Err(e) = child.kill() {
        warn!("{name} pid={pid} kill falhou: {e:#}");
        return;
    }
    // Espera a saída sem bloquear: `try_wait` em loop async.
    for _ in 0..60 {
        match child.try_wait() {
            Ok(Some(status)) => {
                info!("[perf] {name} pid={pid} saiu: {status}");
                return;
            }
            Ok(None) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(e) => {
                warn!("{name} pid={pid} try_wait falhou: {e:#}");
                return;
            }
        }
    }
    warn!("{name} pid={pid} não saiu em 3 s após kill");
}

/// Monta o `ffmpeg` que lê a URL direta com reconnect e entrega PCM no stdout.
///
/// `headers`: linha(s) `http_headers` do `yt-dlp -j` (ex. `User-Agent: ...`),
/// passadas como `-headers` para o ffmpeg não tomar 403.
#[must_use]
pub fn ffmpeg_args(
    url: &str,
    headers: Option<&str>,
    seek_secs: u64,
    af: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostdin".into(),
        "-reconnect".into(),
        "1".into(),
        "-reconnect_streamed".into(),
        "1".into(),
        "-reconnect_delay_max".into(),
        "5".into(),
    ];
    if let Some(h) = headers {
        if !h.trim().is_empty() {
            args.push("-headers".into());
            args.push(h.into());
        }
    }
    if seek_secs > 0 {
        args.push("-ss".into());
        args.push(seek_secs.to_string());
    }
    args.push("-i".into());
    args.push(url.into());
    if let Some(filter) = af.filter(|s| !s.trim().is_empty()) {
        args.push("-af".into());
        args.push(filter.into());
    }
    args.extend(
        ["-f", "s16le", "-ar", "48000", "-ac", "2", "-vn", "pipe:1"]
            .iter()
            .map(|s| (*s).to_string()),
    );
    args
}

/// Sobe o `ffmpeg` com stdout em pipe + thread que drena o stderr (sem ela o
/// ffmpeg travaria quando o pipe de 64 KB enchesse).
///
/// Retorna `(stdout, Child)` — o chamador guarda o `Child` no `ChildGuard` e
/// entrega o `stdout` ao `AudioSource`.
pub fn spawn_ffmpeg(
    url: &str,
    headers: Option<&str>,
    seek_secs: u64,
    af: Option<&str>,
) -> Result<(ChildStdout, Child)> {
    let args = ffmpeg_args(url, headers, seek_secs, af);
    let mut child = StdCommand::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("falha ao executar ffmpeg")?;
    let stdout = child.stdout.take().context("ffmpeg sem stdout")?;
    drain_stderr(child.stderr.take(), "ffmpeg");
    Ok((stdout, child))
}

/// Fallback: `yt-dlp -o - <url> | ffmpeg -i pipe:0 …`. Usado UMA vez quando o
/// ffmpeg falha com 403 abrindo a URL direta.
pub fn spawn_fallback(
    url: &str,
    seek_secs: u64,
    af: Option<&str>,
) -> Result<(Child, ChildStdout, Child)> {
    let mut yt_args: Vec<String> = Vec::new();
    if let Some(c) = crate::resolve::ytdlp_cookies_path() {
        yt_args.push("--cookies".into());
        yt_args.push(c);
    }
    yt_args.extend([
        "--retries".into(),
        "10".into(),
        "--fragment-retries".into(),
        "10".into(),
        "--retry-sleep".into(),
        "http:exp=1:10".into(),
        "--socket-timeout".into(),
        "30".into(),
        "-f".into(),
        "bestaudio[acodec=opus]/bestaudio/best".into(),
        "--js-runtimes".into(),
        "node".into(),
        "-o".into(),
        "-".into(),
        "--no-playlist".into(),
        "--quiet".into(),
        "--no-warnings".into(),
        url.into(),
    ]);
    let mut yt = StdCommand::new("yt-dlp")
        .args(&yt_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("falha ao executar yt-dlp (fallback)")?;
    let yt_stdout = yt.stdout.take().context("yt-dlp sem stdout")?;
    drain_stderr(yt.stderr.take(), "yt-dlp-fallback");

    let mut ff_args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostdin".into(),
    ];
    if seek_secs > 0 {
        ff_args.push("-ss".into());
        ff_args.push(seek_secs.to_string());
    }
    ff_args.push("-i".into());
    ff_args.push("pipe:0".into());
    if let Some(filter) = af.filter(|s| !s.trim().is_empty()) {
        ff_args.push("-af".into());
        ff_args.push(filter.into());
    }
    ff_args.extend(
        ["-f", "s16le", "-ar", "48000", "-ac", "2", "-vn", "pipe:1"]
            .iter()
            .map(|s| (*s).to_string()),
    );
    let mut ff = StdCommand::new("ffmpeg")
        .args(&ff_args)
        .stdin(yt_stdout)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("falha ao executar ffmpeg (fallback)")?;
    let ff_stdout = ff.stdout.take().context("ffmpeg sem stdout")?;
    drain_stderr(ff.stderr.take(), "ffmpeg-fallback");
    Ok((yt, ff_stdout, ff))
}

/// Drena o stderr do filho numa thread dedicada (descarta; loga a 1ª linha).
fn drain_stderr(stderr: Option<std::process::ChildStderr>, name: &'static str) {
    let Some(mut err) = stderr else { return };
    std::thread::Builder::new()
        .name(format!("myst-{name}-stderr"))
        .spawn(move || {
            use std::io::{BufRead, BufReader};
            let mut reader = BufReader::new(&mut err);
            let mut line = String::new();
            let mut first = true;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if first {
                            let l = line.trim();
                            if !l.is_empty() {
                                warn!("[{name} stderr] {l:.300}");
                            }
                            first = false;
                        }
                    }
                }
            }
        })
        .map(|_| ())
        .unwrap_or_else(|e| {
            warn!("falha ao criar thread de stderr ({name}): {e}");
        });
}

/// Leitor PCM: consome o stdout do ffmpeg (bytes `s16le` intercalados),
/// aplica ganho/bass ao vivo e entrega `f32` para o `RawAdapter`.
pub struct AudioSource {
    stdout: Mutex<Option<ChildStdout>>,
    gains: Arc<LiveGains>,
    pending: Vec<u8>,
    bass: BassFilter,
}

impl AudioSource {
    #[must_use]
    pub fn new(stdout: ChildStdout, gains: Arc<LiveGains>) -> Self {
        Self {
            stdout: Mutex::new(Some(stdout)),
            gains,
            pending: Vec::new(),
            bass: BassFilter::new(),
        }
    }
}

impl Read for AudioSource {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        let frames = buf.len() / 8;
        if frames == 0 {
            return Ok(0);
        }
        let need = frames * 4;
        self.bass
            .update(self.gains.bass_db_milli.load(Ordering::Relaxed));
        {
            let mut guard = self.stdout.lock().expect("audio stdout mutex envenenado");
            while self.pending.len() < need {
                let Some(out) = guard.as_mut() else { break };
                let mut chunk = [0u8; 8192];
                match out.read(&mut chunk) {
                    Ok(0) => {
                        *guard = None;
                        break;
                    }
                    Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
                    Err(e) => return Err(e),
                }
            }
        }
        let available = self.pending.len() / 4;
        if available == 0 {
            return Ok(0);
        }
        let use_frames = available.min(frames);
        for i in 0..use_frames {
            let mut l = f32::from(self.gains.apply(i16::from_le_bytes([
                self.pending[i * 4],
                self.pending[i * 4 + 1],
            ])));
            let mut r = f32::from(self.gains.apply(i16::from_le_bytes([
                self.pending[i * 4 + 2],
                self.pending[i * 4 + 3],
            ])));
            l = self.bass.apply(l, 0);
            r = self.bass.apply(r, 1);
            buf[i * 8..i * 8 + 4].copy_from_slice(&(l / 32768.0).to_le_bytes());
            buf[i * 8 + 4..i * 8 + 8].copy_from_slice(&(r / 32768.0).to_le_bytes());
        }
        self.pending.drain(..use_frames * 4);
        Ok(use_frames * 8)
    }
}

impl Seek for AudioSource {
    fn seek(&mut self, _pos: SeekFrom) -> IoResult<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "stream de rede não é seekable",
        ))
    }

    fn stream_position(&mut self) -> IoResult<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "stream de rede não é seekable",
        ))
    }
}

impl MediaSource for AudioSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_args_have_reconnect_and_format() {
        let a = ffmpeg_args("https://x/y", None, 0, None);
        assert!(a.contains(&"-reconnect".to_string()));
        assert!(a.contains(&"-nostdin".to_string()));
        assert!(a.windows(2).any(|w| w == ["-f", "s16le"]));
        assert!(a.windows(2).any(|w| w == ["-ar", "48000"]));
        assert!(a.windows(2).any(|w| w == ["-ac", "2"]));
        assert!(!a.iter().any(|x| x == "-headers"));
        assert_eq!(a.last().unwrap(), "pipe:1");

        let with_h = ffmpeg_args("https://x/y", Some("User-Agent: test\r\n"), 42, None);
        let hi = with_h.iter().position(|x| x == "-headers").unwrap();
        assert_eq!(with_h[hi + 1], "User-Agent: test\r\n");
        let ss = with_h.iter().position(|x| x == "-ss").unwrap();
        assert_eq!(with_h[ss + 1], "42");
    }

    #[test]
    fn gains_passthrough_and_scale() {
        let g = LiveGains::new();
        assert_eq!(g.apply(1000), 1000);
        assert_eq!(g.apply(-32768), -32768);
        g.music_gain_milli.store(2000, Ordering::Relaxed);
        assert_eq!(g.apply(1000), 2000);
        assert_eq!(g.apply(20000), 32767); // clamp
        g.music_gain_milli.store(500, Ordering::Relaxed);
        assert_eq!(g.apply(1001), 500);
    }

    /// Integração local (sem rede/Discord): ffmpeg lê tom sintético e o
    /// `AudioSource` entrega `f32` válido. Prova o caminho pipe→f32.
    #[test]
    fn audiosource_reads_ffmpeg_pcm() {
        use std::io::Read;
        // Tom de 1 s gerado pelo próprio ffmpeg (sem rede).
        let mut gen = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-f",
                "s16le",
                "-ar",
                "48000",
                "-ac",
                "2",
                "-vn",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("ffmpeg de teste");
        let out = gen.stdout.take().expect("stdout");
        let mut src = AudioSource::new(out, LiveGains::new());
        let mut buf = [0u8; 7680]; // 1 bloco de 20 ms em f32 estéreo.
        let n = src.read(&mut buf).expect("read");
        assert_eq!(n, 7680, "bloco cheio de 20 ms");
        // Amostras f32 dentro de [-1, 1] (tom válido, não lixo).
        let l = f32::from_le_bytes(buf[0..4].try_into().unwrap());
        assert!(l.abs() <= 1.0, "amostra fora da faixa: {l}");
        // Mata antes do wait: o ffmpeg trava escrevendo no pipe que ninguém
        // mais lê (só consumimos 20 ms de 1 s gerado).
        let _ = gen.kill();
        let _ = gen.wait();
    }
}
