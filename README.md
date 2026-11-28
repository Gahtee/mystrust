# MystMusic

Bot de música para Discord escrito em Rust. Cada processo atende **uma**
instância (`myst1` com prefixo `!`, `myst2` com `.`), e o estado é isolado por
`(bot, servidor)`.

- **Stack:** [serenity](https://github.com/serenity-rs/serenity) (gateway/HTTP),
  [songbird](https://github.com/serenity-rs/songbird) (voz), `rusqlite` (SQLite
  embutido), `yt-dlp` + `ffmpeg` (resolução e áudio).
- **Runtime:** um processo por instância; o systemd sobe um serviço por `.env`.

## Como funciona

Fluxo de uma reprodução:

```
Discord (gateway) → discord.rs → player.rs (motor) → state.rs (fila em memória)
                                   │
                     resolve.rs → yt-dlp (metadados + URL direta)
                                   │
                     audio/source.rs → ffmpeg → songbird → voice.rs
                                   │   (PCM s16le 48 kHz)
                              ui.rs (embed/painel, editado no lugar)

Persistência: db/mod.rs (SQLite: play_logs, playlists, playlist_tracks)
```

**Pipeline de áudio:** `yt-dlp` resolve metadados + URL direta → `ffmpeg`
(aplica filtros de bass/nightcore quando ativos) → PCM s16le 48 kHz estéreo →
`RawAdapter` do songbird. Há um semáforo de **1 `yt-dlp` por processo** (o
challenge do YouTube satura a CPU). Se o `ffmpeg` abrir a URL e receber 403, há
fallback `yt-dlp -o - | ffmpeg`.

**Painel:** um único embed "Tocando Agora" por guild, **editado no lugar** a cada
troca de faixa (não duplicado), com botões e um ticker de progresso a cada 15 s.

## Mapa de módulos

| Módulo | Responsabilidade |
| --- | --- |
| `config` | `BotId` (enum `Myst1`/`Myst2`) e `BotConfig` carregado do `.env`. |
| `discord` | Gateway, roteamento de comandos de texto e botões, `run_client`. |
| `slash` | Definição/deploy/dispatch dos slash commands. |
| `player` | Motor de reprodução: fila, geração, `LivePlayback`, painel, autoplay. |
| `state` | Fila em memória por `(bot, guild)` + histórico recente. |
| `resolve` | Chama `yt-dlp` (com semáforo/timeout) e normaliza queries. |
| `audio` | `spawn_ffmpeg`/`spawn_fallback`, `ChildGuard`, `LiveGains`, `AudioFx`. |
| `voice` | Join/leave com checagem de permissão, timeout e retry. |
| `db` | SQLite (`schema.sql`): `play_logs`, `playlists`, `playlist_tracks`. |
| `spotify` | Integração opcional com a Web API do Spotify. |
| `ui` | Embeds e componentes (painel, filas, playlists, histórico). |
| `format` | Formatação de tempo, barra de progresso e parsing de `seek`. |

## Pré-requisitos

- Rust **1.83+** (edition 2021).
- `yt-dlp` e `ffmpeg` no `PATH`.
- **deno** recomendado (solver JS do `yt-dlp`; `node` é a reserva automática):

  ```sh
  curl -fsSL https://deno.land/install.sh | DENO_INSTALL="$HOME/.deno" sh
  # no .env: DENO_PATH=$HOME/.deno/bin/deno
  ```

- Bibliotecas de sistema para compilar: `build-essential cmake pkg-config
  libopus-dev libsqlite3-dev`.

## Configuração

Cada instância tem seu próprio arquivo `.env.<id>`. Copie o exemplo (que tira o
`.example`) e preencha:

```sh
cp .env.myst1.example .env.myst1   # myst1 (PREFIX=!)
cp .env.myst2.example .env.myst2   # myst2 (PREFIX=.)
```

| Variável | Obrigatória | Descrição |
| --- | --- | --- |
| `TOKEN` | sim | Token do bot (Developer Portal → Bot). |
| `CLIENT` | sim | Application (client) ID numérico. |
| `MYST_ID` | sim | Instância (`myst1`/`myst2`). |
| `PREFIX` | sim | Prefixo de texto (1 caractere). |
| `ENABLE_SLASH` | não | `1` registra slash commands; `0`/off desliga. |
| `GUILDS` | não | IDs de guilds de teste (vírgula) p/ deploy de slash. |
| `OWNER_IDS` | não | IDs dos donos (SFX, `botmorreu`), separados por vírgula. |
| `DATABASE_PATH` | não | Caminho do SQLite (padrão `db/mystmusic.db`). |
| `RUST_LOG` | não | `EnvFilter` de log. |
| `DENO_PATH` | não | Caminho absoluto do deno. |
| `YTDLP_COOKIES_PATH` | não | Cookies Netscape; fallback `cookies.txt`. |
| `SPOTIFY_CLIENT_ID` / `SPOTIFY_CLIENT_SECRET` | não | Habilitam a API oficial (paginação completa). |

> Nunca commite `.env*` com valores — só os `.example` vão ao git.

### Mais de 2 instâncias

O código conhece apenas `myst1` e `myst2` (`enum BotId` em `src/config.rs`;
`bot_id_from_env()` em `src/discord.rs` só reconhece `"myst2"`). Para um 3º bot:

1. Adicione a variante ao `enum BotId` (e a `name()`/`expected_prefix()`).
2. Estenda `bot_id_from_env()` para reconhecer o novo `MYST_ID`.
3. Copie `.env.myst2.example` → `.env.myst3.example`, ajuste e gere `.env.myst3`.
4. Rode com `DOTENV_FILE=.env.myst3 MYST_ID=myst3` (systemd: `mystmusic@myst3`).

## Build e execução

```sh
cargo build --release

# rodar uma instância (o binário lê DOTENV_FILE, default .env)
DOTENV_FILE=.env.myst1 MYST_ID=myst1 ./target/release/mystmusic
```

Subcomandos do binário:

```sh
mystmusic              # inicia o bot
mystmusic deploy-slash # registra slash commands nas GUILDS do .env
mystmusic clear-slash  # remove slash commands das GUILDS + globais
mystmusic --help
```

## Comandos

Comandos de texto (prefixo da instância) e slash equivalentes. `play`/`skip`/
`stop` etc. existem nos dois; o texto tem aliases.

| Comando | Ação |
| --- | --- |
| `play <música>` (`p`, `pn`/`playnow`, `playsc`) | Enfileira (ou toca já, se fila vazia). `playsc` busca no SoundCloud. |
| `skip` (`s`, `next`, `fs`) | Pula a faixa atual. |
| `stop` (`dc`, `sair`) | Para, limpa a fila e sai do canal. |
| `pause` / `resume` | Pausa / retoma. |
| `restart` | Reinicia a faixa atual. |
| `seek <tempo>` | Pula para `MM:SS`, `H:MM:SS` ou segundos. |
| `queue` (`q`) | Mostra a fila (paginada). |
| `np` (`nowplaying`) | Mostra a faixa atual. |
| `remove <pos>` / `move <de> <para>` | Edita a fila. |
| `shuffle` / `loop` / `autoplay` | Embaralha / loop da faixa / autoplay. |
| `bass <dB>` / `nightcore <vel>` | Ajusta FX ao vivo / por restart. |
| `goto <página>` | Pula para página da fila. |
| `clear` | Limpa a fila futura (mantém a atual). |
| `playlist <sub>` | `criar`/`excluir`/`renomear`/`add`/`remover`/`mover`/`listar`/`tocar`. |
| `playlists` | Lista playlists (servidor). |
| `history` | Histórico do servidor (paginado). |
| `ping` / `help` | Latência / ajuda. |

> `back`/`previous` e `volume` ainda não foram portados (respondem com aviso).

## Deploy

Instalar a unit systemd (template `mystmusic@.service`, lê `/opt/mystmusic/.env.%i`):

```sh
./scripts/install-systemd.sh
sudo systemctl enable --now mystmusic@myst1
sudo systemctl enable --now mystmusic@myst2
```

Build + deploy de slash + restart do serviço:

```sh
DOTENV_FILE=.env.myst1 MYST_ID=myst1 SERVICE=mystmusic@myst1 ./scripts/deploy.sh
```

Apenas registrar slash commands:

```sh
DOTENV_FILE=.env.myst1 MYST_ID=myst1 ./scripts/deploy-slash.sh
```

## Desenvolvimento

```sh
cargo test          # formato/seek, fila/estado, db, resolve, ffmpeg args, discord routing
cargo clippy -- -D warnings
cargo fmt --check
```

Para adicionar um comando: crie-o em `slash::definitions()` e trate em
`slash::handle()`; o texto correspondente vai em `discord::handle_command`.

## Atualizar yt-dlp (Raspberry Pi 4, Ubuntu 24.04)

```sh
~/.local/bin/yt-dlp -U          # ou: python3 -m pip install -U yt-dlp / pipx upgrade yt-dlp
# timer diário (opcional): systemd/ytdlp-update.{service,timer}
```

## Ainda não portado do projeto JS

Mixer overlay/SFX de entrada, `back`/`previous`, `volume` global, prefetch/
reconexão avançada e demais paridades menores de UX.