#!/usr/bin/env bash
set -euo pipefail
YTDLP="${YTDLP:-$HOME/.local/bin/yt-dlp}"
"$YTDLP" -U
"$YTDLP" --version
