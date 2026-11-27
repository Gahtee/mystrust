#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
: "${DOTENV_FILE:=.env}"
: "${MYST_ID:=myst1}"
: "${SERVICE:=mystmusic@${MYST_ID}}"

cargo build --release
DOTENV_FILE="$DOTENV_FILE" MYST_ID="$MYST_ID" ./target/release/mystmusic deploy-slash

if command -v systemctl >/dev/null 2>&1 && systemctl list-unit-files | grep -q '^mystmusic@'; then
  sudo systemctl restart "$SERVICE"
  sudo systemctl status "$SERVICE" --no-pager -n 20 || true
else
  echo "Serviço systemd ${SERVICE} não instalado; build+deploy-slash concluídos."
fi
