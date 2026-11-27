#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UNIT_SRC="$ROOT/systemd/mystmusic@.service"
UNIT_DST="/etc/systemd/system/mystmusic@.service"

sudo install -m 0644 "$UNIT_SRC" "$UNIT_DST"
sudo systemctl daemon-reload
echo "Instalado $UNIT_DST"
echo "Exemplos:"
echo "  sudo systemctl enable --now mystmusic@myst1"
echo "  sudo systemctl enable --now mystmusic@myst2"
