# MystMusic (Rust)

Bot de música para Discord em Rust. Um processo por instância
(`myst1` com `!`, `myst2` com `.`), estado por (bot, servidor).

## Estado atual

Implementado (MVP de reprodução + utilitários de baixo custo):

- Prefixo por instância, `ping`, `help`.
- Reprodução: `play`/`p`, `playsc` (SoundCloud search), `playnow`/`pn`, `skip`, `stop`, `pause`, `resume`, `restart`, `seek`, `queue`, `np`.
- Fila: `remove`, `move`, `shuffle`, `loop`.
- Histórico: `history` (lê `play_logs` no SQLite; play start/fail são registrados).
- Voz: join com checagem de permissão/lotação, timeout+retry, autoleave canal vazio, shutdown limpo SIGINT/SIGTERM.
- Áudio: yt-dlp resolve metadado+URL direta; ffmpeg→PCM s16le 48k→songbird. Semáforo 1 yt-dlp/processo. Fallback 403 via `yt-dlp -o - | ffmpeg`. Cookies opcionais via `YTDLP_COOKIES_PATH` (ou `cookies.txt`).
- SQLite com schema compatível (`play_logs`, `playlists`, `playlist_tracks`) e índices.
- Slash: deploy/clear por guild; comandos base + `autoplay` + `playlist/playlists`.
- Painel com botões incluindo autoplay; playlists estilo JS sem curtidas; autoplay por Mix/relacionadas YouTube com anti-repetição.
- Spotify: track/album/playlist/artist/show. Com `SPOTIFY_CLIENT_ID/SECRET` usa API oficial e pagina playlist inteira; sem credenciais usa embed e avisa limite ~100.
- Bass ao vivo (sem reiniciar faixa) e nightcore por restart ffmpeg; histórico paginado com botões/goto modal; goto modal em fila/playlists.
- Paridade de comandos/UX (parcial): aliases comuns (`fs`, `dc`, `nowplaying`, `playnext`), `/clear` e `!clear` para limpar fila futura, mensagens claras para `back/volume` ainda não portados.

Ainda não portado do JS (exceto SFX de entrada, fora de escopo): mixer overlay/SFX, prefetch/reconexão avançada de paridade, `back/previous`, `volume` global, e demais paridades menores de UX/comportamento.

## Configuração

Cada instância tem seu próprio arquivo `.env.<id>`. Copie o exemplo (tira o
`.example`) e preencha:

```sh
cp .env.myst1.example .env.myst1   # myst1 (PREFIX=!)
cp .env.myst2.example .env.myst2   # myst2 (PREFIX=.)
```

Rode apontando o arquivo e o id da instância:

```sh
DOTENV_FILE=.env.myst1 MYST_ID=myst1 cargo run
DOTENV_FILE=.env.myst2 MYST_ID=myst2 cargo run
```

Nunca commite `.env*` com valores (só os `.example` vão ao git).

Variáveis relevantes:

- `TOKEN`, `CLIENT`, `MYST_ID`, `PREFIX`, `GUILDS`, `OWNER_IDS`, `DATABASE_PATH`, `RUST_LOG`.
- `DENO_PATH`: caminho absoluto do deno (solver JS do yt-dlp). O bot usa `deno:<DENO_PATH>` primeiro e `node` de reserva.
- `YTDLP_COOKIES_PATH`: cookies Netscape para yt-dlp (opcional; fallback `cookies.txt` se existir).
- `SPOTIFY_CLIENT_ID`/`SPOTIFY_CLIENT_SECRET`: opcionais; habilitam Spotify API oficial com paginação completa de playlist/álbum.
- `ENABLE_SLASH`: reservado (deploy/controlado via CLI por enquanto).

### Mais de 2 instâncias

O código hoje conhece só `myst1` e `myst2` (`enum BotId` em `src/config.rs`;
`bot_id_from_env()` em `src/discord.rs` só reconhece `"myst2"`). Para um 3º bot:

1. Adicione a variante ao `enum BotId` (e a `name()`/`expected_prefix()`).
2. Estenda `bot_id_from_env()` para reconhecer o novo `MYST_ID`.
3. Copie `.env.myst2.example` para `.env.myst3.example`, ajuste e gere `.env.myst3`.
4. Rode com `DOTENV_FILE=.env.myst3 MYST_ID=myst3` (systemd: `mystmusic@myst3`).

## Atualizar yt-dlp (Raspberry Pi 4, Ubuntu 24.04)

Este projeto usa o binário em `~/.local/bin/yt-dlp` (ou o primeiro `yt-dlp` no PATH). Atualização simples:

```sh
~/.local/bin/yt-dlp -U
# ou, se instalado via pip/pipx:
# python3 -m pip install -U yt-dlp
# pipx upgrade yt-dlp
```

Script rápido:

```sh
#!/usr/bin/env bash
set -euo pipefail
YTDLP="${YTDLP:-$HOME/.local/bin/yt-dlp}"
"$YTDLP" -U
"$YTDLP" --version
```

## Slash commands e deploy operacional

Deploy (registra nas `GUILDS` do `.env`, atualiza na hora; limpa globais para evitar duplicação):

```sh
DOTENV_FILE=.env.myst1 MYST_ID=myst1 cargo run -- deploy-slash
# release:
./target/release/mystmusic deploy-slash
# ou script:
DOTENV_FILE=.env.myst1 MYST_ID=myst1 ./scripts/deploy-slash.sh
```

Limpar: `cargo run -- clear-slash`.

Deploy completo (build release + deploy slash + restart systemd se instalado):

```sh
DOTENV_FILE=.env.myst1 MYST_ID=myst1 SERVICE=mystmusic@myst1 ./scripts/deploy.sh
```

Instalar unit systemd:

```sh
./scripts/install-systemd.sh
sudo systemctl enable --now mystmusic@myst1
```

Definições e handlers ficam em `src/slash.rs` (`definitions()` + `handle()`), para adicionar comandos novos sem espalhar lógica.

## Dependências externas

- `yt-dlp` + `ffmpeg` no PATH.
- **deno** recomendado (challenge do YouTube):

```sh
curl -fsSL https://deno.land/install.sh | DENO_INSTALL="$HOME/.deno" sh
# no .env: DENO_PATH=$HOME/.deno/bin/deno
```

## Build

Pré-requisitos do sistema: `build-essential cmake pkg-config libopus-dev libsqlite3-dev`.

```sh
cargo check
cargo test
cargo build --release
```

## Testes

```sh
cargo test   # formato/seek, fila/estado, db, resolve args/erros, ffmpeg args, discord routing
cargo clippy -- -D warnings
cargo fmt --check
```
