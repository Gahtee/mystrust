#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
: "${DOTENV_FILE:=.env}"
: "${MYST_ID:=myst1}"
DOTENV_FILE="$DOTENV_FILE" MYST_ID="$MYST_ID" cargo run --release -- deploy-slash
