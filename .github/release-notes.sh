#!/usr/bin/env bash
# Gibt den Abschnitt einer Version aus CHANGELOG.md aus. Fehlt er oder ist er
# leer, endet das Skript mit Fehler, damit kein Release ohne Beschreibung entsteht.
set -euo pipefail

version="${1:?Aufruf: release-notes.sh <Version>}"
text="$(awk -v kopf="## $version" '
  index($0, "## ") == 1 { an = ($0 == kopf || index($0, kopf " ") == 1); next }
  an { print }
' CHANGELOG.md)"
if [ -z "${text//[[:space:]]/}" ]; then
  echo "CHANGELOG.md hat keinen Abschnitt „## $version“." >&2
  exit 1
fi
printf '%s\n' "$text"
