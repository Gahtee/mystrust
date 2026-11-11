# MystMusic (Rust)

Bot de música para Discord, reescrito em Rust. Um processo por instância
(`myst1` com `!`, `myst2` com `.`), estado por (bot, servidor).

## Fase 0 — esqueleto

- `!ping` (myst1) / `.ping` (myst2) respondem `pong`.
- SQLite com as tabelas do bot JS + índices (`db/mystmusic.db`).
- `tracing` com filtro via `RUST_LOG`; tempos com prefixo `[perf]`.
- systemd de exemplo em `systemd/` (serviço template + timer do yt-dlp).

## Configuração

```sh
cp .env.example .env        # myst1 (PREFIX=!)
# myst2: cp .env.myst2.example .env.myst2  (+ DOTENV_FILE=.env.myst2 MYST_ID=myst2)
```

Nunca commite `.env*` com valores (só os `.example` vão ao git).

## Build no Pi (aarch64, sem root)

Pré-requisitos do sistema (pedir ao dono para instalar com sudo):
`build-essential cmake pkg-config libopus-dev libsqlite3-dev`.

Sem eles, o build usa toolchain em espaço de usuário
(`~/.local/bin/zig-cc` como `CC` + ninja + cmake binários locais);
o linker do projeto está fixado em `.cargo/config.toml`.
LTO `thin` + `codegen-units=2` no release (Fase 0: evita estouro de RAM no link).

```sh
export PATH="$HOME/.cargo/bin:$HOME/.local/cmake/bin:$HOME/.local/bin:/usr/bin:/bin"
export CC="$HOME/.local/bin/zig-cc" CMAKE_GENERATOR="Ninja"
cargo test
cargo build --release
```

## Testes

```sh
cargo test   # funções puras: seek (casos do smoke.js), tempo, rádio/playlist, fila, banco
cargo clippy -- -D warnings
cargo fmt --check
```
